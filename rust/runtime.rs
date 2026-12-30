use crate::{
    config::{self, CACHE, Config, Ini, Result},
    process::{capture, command},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone)]
pub struct Runtime {
    pub stable: Channel,
    pub prerelease: Option<Channel>,
    pub gain: Option<PathBuf>,
    pub captions: Option<PathBuf>,
}

#[derive(Clone)]
pub struct Channel {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub version: String,
    pub capabilities: Capabilities,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Capabilities {
    pub encoders: Vec<String>,
    pub cuvid: Vec<String>,
    pub fdk: bool,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
}

pub struct Update {
    pub available: Option<String>,
    pub required: Option<semver::Version>,
}

fn agent(timeout: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout)))
        .user_agent(format!("EA-Media-Tools/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn get(url: &str) -> Result<String> {
    if !url.starts_with("https://") {
        return Err("Runtime and configuration URLs must use HTTPS".into());
    }
    Ok(agent(12).get(url).call()?.body_mut().read_to_string()?)
}

fn fetch<T: serde::de::DeserializeOwned>(url: &str) -> Result<T> {
    Ok(serde_json::from_str(&get(url)?)?)
}

fn version(tag: &str) -> Option<semver::Version> {
    tag.trim_start_matches(['v', 'V']).parse().ok()
}

fn major_minor(tag: &str) -> Option<(u64, u64)> {
    let version = version(tag)?;
    Some((version.major, version.minor))
}

fn required_update(body: &str, current: &semver::Version) -> Result<Option<semver::Version>> {
    let ini = Ini::parse(&format!("[Update]\n{body}"))?;
    if !ini.flag("Update", "urgentUpdate")? {
        return Ok(None);
    }
    let target = version(ini.required("Update", "minVersion")?).ok_or("Invalid update version")?;
    if target < *current {
        return Err("The published policy is older than this installation. Retry after the release policy refreshes.".into());
    }
    Ok((target != *current).then_some(target))
}

pub fn check_update(config: &Ini) -> Result<Update> {
    let repo = config.required("App", "update_repository")?;
    let current = version(env!("CARGO_PKG_VERSION")).unwrap();
    let policy_url = format!("https://raw.githubusercontent.com/{repo}/main/updatepolicy");
    let body = get(&policy_url).map_err(|err| format!("Cannot verify update policy. {err}"))?;
    let required = required_update(&body, &current)?;
    let available = if required.is_none() {
        fetch::<Release>(&format!(
            "https://api.github.com/repos/{repo}/releases/latest"
        ))
        .ok()
        .and_then(|release| (version(&release.tag_name)? > current).then_some(release.tag_name))
    } else {
        None
    };
    Ok(Update {
        available,
        required,
    })
}

pub fn refresh_configuration(config: &mut Config) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(config_url) = config.ini.get("App", "config_source_url") else {
        return errors;
    };
    let decoded = (|| -> Result<Ini> {
        let path = config.root.join("config.ini");
        let remote = get(config_url)?;
        // Sources from older releases may not have the Rust app's required keys yet.
        let remote_config = Ini::parse(&remote)?;
        config::validate(&remote_config)?;
        let text = config::refreshed_config(&remote, &fs::read_to_string(&path)?);
        let parsed = Ini::parse(&text)?;
        config::write_atomic(&path, &text)?;
        Ok(parsed)
    })();
    match decoded {
        Ok(ini) => config.ini = ini,
        Err(error) => errors.push(format!("Config refresh: {error}")),
    }
    if let Some(preset_url) = config.ini.get("App", "preset_source_url") {
        let result = (|| -> Result<()> {
            let text = get(preset_url)?;
            let parsed = Ini::parse(&text)?;
            if parsed.version("Version:").is_some_and(|remote| {
                config
                    .presets
                    .version("Version:")
                    .is_none_or(|local| remote > local)
            }) {
                for name in ["Archive", "Regular", "Streaming", "Cellular", "Music Video"] {
                    let _ = crate::encode::Options::preset(&config.ini, &parsed, name, None, &[])?;
                }
                config::write_atomic(&config.root.join("presets.ini"), &text)?;
                config.presets = parsed;
            }
            Ok(())
        })();
        if let Err(error) = result {
            errors.push(format!("Preset refresh: {error}"));
        }
    }
    errors
}

fn managed_folder(root: &Path, channel: &str, tools: &[&str]) -> Option<PathBuf> {
    let dir = root.join(channel);
    (dir.join("release-tag").is_file()
        && tools
            .iter()
            .all(|name| dir.join(executable(name)).is_file()))
    .then_some(dir)
}

fn development_tool(name: &str) -> Option<PathBuf> {
    std::env::var_os(format!("EA_{}_PATH", name.to_ascii_uppercase())).map(PathBuf::from)
}

fn stable_tools(packaged: bool, root: &Path) -> Result<(PathBuf, PathBuf)> {
    if let Some(dir) = managed_folder(root, "ffmpeg-stable", &["ffmpeg", "ffprobe"]) {
        return Ok((
            dir.join(executable("ffmpeg")),
            dir.join(executable("ffprobe")),
        ));
    }
    if packaged {
        return Err("Jellyfin FFmpeg and FFprobe are missing. Check your connection and retry the download.".into());
    }
    let tool = |name| development_tool(name).unwrap_or_else(|| executable(name).into());
    Ok((tool("ffmpeg"), tool("ffprobe")))
}

impl Runtime {
    pub fn load(config: &Config, notify: &(impl Fn(String) + Sync)) -> Result<Self> {
        let target = std::path::absolute(config.root.join("lib"))?;
        if config.packaged {
            fs::create_dir_all(&target)?;
        }
        let (stable, prerelease) = if config.packaged {
            std::thread::scope(|scope| {
                let list = scope.spawn(|| {
                    fetch::<Vec<Release>>(config.ini.required("App", "ffmpeg_releases_api")?)
                });
                let stable = fetch::<Release>(config.ini.required("App", "ffmpeg_release_api")?);
                let pre = list
                    .join()
                    .unwrap_or_else(|_| Err("Release lookup failed".into()))
                    .ok()
                    .and_then(|releases| {
                        releases
                            .into_iter()
                            .find(|release| release.prerelease && !release.draft)
                    });
                let pre = pre.filter(|pre| {
                    stable
                        .as_ref()
                        .ok()
                        .and_then(|stable| {
                            major_minor(&stable.tag_name).zip(major_minor(&pre.tag_name))
                        })
                        .is_some_and(|(stable, prerelease)| prerelease > stable)
                });
                let install = |release: &Release, channel| -> Result<PathBuf> {
                    let suffix = ffmpeg_asset().ok_or("No managed FFmpeg for this platform")?;
                    let asset = release
                        .assets
                        .iter()
                        .find(|asset| asset.name.ends_with(suffix))
                        .ok_or("No matching FFmpeg asset")?;
                    install_runtime(
                        &target,
                        channel,
                        release,
                        asset,
                        &["ffmpeg", "ffprobe"],
                        notify,
                    )
                };
                let managed_stable = stable
                    .and_then(|release| install(&release, "ffmpeg-stable"))
                    .map_err(|error| notify(error.to_string()))
                    .ok();
                let managed_pre = pre.and_then(|release| {
                    install(&release, "ffmpeg-unstable")
                        .map_err(|error| notify(error.to_string()))
                        .ok()
                });
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>((managed_stable, managed_pre))
            })?
        } else {
            (None, None)
        };

        let (ffmpeg, ffprobe) = stable_tools(config.packaged, &target)?;
        if config.packaged && stable.is_none() {
            notify("Using locally installed Jellyfin FFmpeg".into());
        }
        notify(format!("FFmpeg: {}", ffmpeg.display()));
        notify(format!("FFprobe: {}", ffprobe.display()));
        notify("Verifying FFmpeg and hardware capabilities".into());
        let stable = channel(config, ffmpeg, ffprobe, true)?;
        let prerelease = prerelease.and_then(|folder| {
            channel(
                config,
                folder.join(executable("ffmpeg")),
                folder.join(executable("ffprobe")),
                false,
            )
            .map_err(|error| notify(error.to_string()))
            .ok()
        });

        let optional = |name: &str, setting: &str, suffix: Option<&str>| {
            let installed = if config.packaged
                && let Some(suffix) = suffix
            {
                (|| -> Result<PathBuf> {
                    let release: Release = fetch(config.ini.required("App", setting)?)?;
                    let asset = release
                        .assets
                        .iter()
                        .find(|asset| asset.name.ends_with(suffix))
                        .ok_or("Matching optional runtime asset is unavailable")?;
                    let folder = install_runtime(&target, name, &release, asset, &[name], notify)?;
                    Ok(folder.join(executable(name)))
                })()
                .map_err(|error| notify(format!("{name}: {error}")))
                .ok()
            } else {
                None
            };
            installed
                .or_else(|| {
                    managed_folder(&target, name, &[name]).map(|dir| dir.join(executable(name)))
                })
                .or_else(|| {
                    if config.packaged {
                        None
                    } else {
                        development_tool(name)
                    }
                })
        };
        let (gain, captions) = std::thread::scope(|scope| {
            let gain = scope.spawn(|| {
                optional(
                    "rsgain",
                    "rsgain_release_api",
                    match (std::env::consts::OS, std::env::consts::ARCH) {
                        ("windows", "x86_64") => Some("-win64.zip"),
                        ("macos", "x86_64") => Some("-macOS-x86_64.zip"),
                        ("macos", "aarch64") => Some("-macOS-arm64.zip"),
                        ("linux", "x86_64") => Some("-Linux.tar.xz"),
                        _ => None,
                    },
                )
            });
            let captions = optional(
                "ccextractor",
                "ccextractor_release_api",
                match (std::env::consts::OS, std::env::consts::ARCH) {
                    ("windows", _) => Some("_win_portable.zip"),
                    ("linux", "x86_64") => Some("ccextractor-linux-systemlibs-x86_64.tar.gz"),
                    _ => None,
                },
            );
            (gain.join().unwrap_or_default(), captions)
        });
        Ok(Self {
            stable,
            prerelease,
            gain,
            captions,
        })
    }

    pub fn channel(&self, stable: bool) -> &Channel {
        if stable {
            &self.stable
        } else {
            self.prerelease.as_ref().unwrap_or(&self.stable)
        }
    }
}

fn executable(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

fn ffmpeg_asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("_portable_win64-clang-gpl.zip"),
        ("windows", "aarch64") => Some("_portable_winarm64-clang-gpl.zip"),
        ("macos", "x86_64") => Some("_portable_mac64-gpl.tar.xz"),
        ("macos", "aarch64") => Some("_portable_macarm64-gpl.tar.xz"),
        ("linux", "x86_64") => Some("_portable_linux64-gpl.tar.xz"),
        ("linux", "aarch64") => Some("_portable_linuxarm64-gpl.tar.xz"),
        _ => None,
    }
}

fn tool_output(path: &Path, args: &[&str]) -> Result<String> {
    let result = capture(command(path).args(args), Duration::from_secs(15))?;
    if !result.status.success() {
        return Err(format!(
            "{}: {}",
            path.display(),
            String::from_utf8_lossy(&result.stderr)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned()
        + &String::from_utf8_lossy(&result.stderr))
}

// Windows can briefly hold the directory open after the verification processes exit.
fn move_runtime(from: &Path, to: &Path) -> std::io::Result<()> {
    for attempt in 0..=6 {
        match fs::rename(from, to) {
            Err(err)
                if cfg!(windows) && attempt < 6 && matches!(err.raw_os_error(), Some(5 | 32)) =>
            {
                std::thread::sleep(Duration::from_millis(50 << attempt));
            }
            result => return result,
        }
    }
    unreachable!()
}

fn restore_archive(cache: &Path, archive: &Path, asset: &Asset) -> Result<()> {
    let mut reader = fs::File::open(cache)?.take(asset.size + 1);
    if asset.digest.is_none() {
        return Err("Missing release checksum".into());
    }
    save_archive(&mut reader, archive, asset)
}

fn cache_archive(archive: &Path, cache: &Path) -> Result<()> {
    let parent = cache.parent().ok_or("Missing cache directory")?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    std::io::copy(&mut fs::File::open(archive)?, &mut temp)?;
    temp.persist(cache)?;
    Ok(())
}

fn download_archive(asset: &Asset, archive: &Path) -> Result<()> {
    let agent = agent(300);
    let mut response = agent.get(&asset.browser_download_url).call()?;
    let mut reader = response.body_mut().as_reader().take(asset.size + 1);
    save_archive(&mut reader, archive, asset)
}

fn save_archive(reader: &mut impl Read, archive: &Path, asset: &Asset) -> Result<()> {
    let mut writer = fs::File::create(archive)?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut written = 0;
    loop {
        let length = reader.read(&mut buffer)?;
        if length == 0 {
            break;
        }
        written += length as u64;
        writer.write_all(&buffer[..length])?;
        digest.update(&buffer[..length]);
    }
    drop(writer);
    if written != asset.size
        || asset
            .digest
            .as_ref()
            .is_some_and(|expected| expected != &format!("sha256:{:x}", digest.finalize()))
    {
        return Err("Runtime download did not match its release metadata".into());
    }
    Ok(())
}

fn install_runtime(
    root: &Path,
    name: &str,
    release: &Release,
    asset: &Asset,
    tools: &[&str],
    notify: &impl Fn(String),
) -> Result<PathBuf> {
    let folder = root.join(name);
    let manifest = folder.join("release-tag");
    if fs::read_to_string(manifest).ok().as_deref() == Some(&release.tag_name)
        && tools
            .iter()
            .all(|tool| folder.join(executable(tool)).is_file())
    {
        return Ok(folder);
    }
    if !asset
        .browser_download_url
        .starts_with("https://github.com/")
        || asset.size > 750_000_000
        || Path::new(&asset.name)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(&asset.name)
    {
        return Err("Invalid runtime asset".into());
    }
    let stage = tempfile::tempdir_in(root)?;
    let archive = stage.path().join(&asset.name);
    // Replacing a macOS app bundle also replaces its Resources directory.
    // Cache only archives with an upstream checksum and never run tools here.
    let cache = if cfg!(target_os = "macos") && asset.digest.is_some() {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library/Caches/io.github.eaforlife.ea-media-tools")
                .join(name)
        })
    } else {
        None
    };
    if cache
        .as_ref()
        .is_some_and(|path| restore_archive(path, &archive, asset).is_ok())
    {
        notify(format!("Reusing {name} {}", release.tag_name));
    } else {
        notify(format!("Downloading {name} {}", release.tag_name));
        download_archive(asset, &archive)?;
        if let Some(cache) = cache {
            let _ = cache_archive(&archive, &cache);
        }
    }
    notify(format!("Extracting {name}"));
    let extracted = stage.path().join("extracted");
    fs::create_dir(&extracted)?;
    let listing = capture(
        command("tar").arg("-tf").arg(&archive),
        Duration::from_secs(45),
    )?;
    if !listing.status.success()
        || String::from_utf8_lossy(&listing.stdout)
            .lines()
            .any(|line| {
                line.starts_with(['/', '\\'])
                    || line.contains(':')
                    || line.split(['/', '\\']).any(|part| part == "..")
            })
    {
        return Err("Runtime archive contains invalid paths".into());
    }
    let unpack = capture(
        command("tar")
            .arg("-xf")
            .arg(&archive)
            .arg("-C")
            .arg(&extracted),
        Duration::from_secs(120),
    )?;
    if !unpack.status.success() {
        return Err(String::from_utf8_lossy(&unpack.stderr).into_owned().into());
    }
    let main = find_tool(&extracted, tools[0])?.ok_or("Runtime executable is missing")?;
    let binaries = main.parent().ok_or("No runtime directory")?;
    if main != binaries.join(executable(tools[0])) {
        fs::rename(&main, binaries.join(executable(tools[0])))?;
    }
    for tool in tools {
        tool_output(
            &binaries.join(executable(tool)),
            &[if ["ffmpeg", "ffprobe"].contains(tool) {
                "-version"
            } else {
                "--version"
            }],
        )
        .map_err(|err| format!("Could not verify {tool}: {err}"))?;
    }
    config::write_atomic(&binaries.join("release-tag"), &release.tag_name)?;
    let backup = stage.path().join("previous");
    if folder.exists() {
        move_runtime(&folder, &backup)?;
    }
    if let Err(error) = move_runtime(binaries, &folder) {
        if backup.exists() && move_runtime(&backup, &folder).is_err() {
            let backup = stage.keep().join("previous");
            return Err(format!("{error}. Previous runtime is at {}", backup.display()).into());
        }
        return Err(format!(
            "Cannot move {} into {}: {error}",
            binaries.display(),
            folder.display()
        )
        .into());
    }
    Ok(folder)
}

fn find_tool(path: &Path, name: &str) -> Result<Option<PathBuf>> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let candidate = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if file_type.is_file()
            && (candidate == executable(name)
                || (name == "ccextractor"
                    && cfg!(windows)
                    && ["ccextractorwinfull.exe", "ccextractorwin.exe"]
                        .contains(&candidate.as_str())))
        {
            return Ok(Some(entry.path()));
        }
        if file_type.is_dir()
            && !crate::media::linked(&entry.metadata()?)
            && let Some(found) = find_tool(&entry.path(), name)?
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn driver() -> String {
    if cfg!(target_os = "macos") {
        return tool_output(Path::new("sw_vers"), &["-buildVersion"])
            .unwrap_or_default()
            .trim()
            .to_owned();
    }
    if cfg!(windows) {
        let windows = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or("C:\\Windows".into());
        let powershell = windows.join("System32/WindowsPowerShell/v1.0/powershell.exe");
        return tool_output(&powershell, &["-NoProfile", "-NonInteractive", "-Command",
            "Get-CimInstance Win32_VideoController | Sort-Object PNPDeviceID | ForEach-Object { $_.Name + ':' + $_.DriverVersion }"])
            .unwrap_or_default().lines().collect::<Vec<_>>().join("|");
    }
    let nvidia = tool_output(
        Path::new("nvidia-smi"),
        &["--query-gpu=driver_version", "--format=csv,noheader"],
    )
    .unwrap_or_default();
    let kernel = tool_output(Path::new("uname"), &["-r"]).unwrap_or_default();
    let mesa = tool_output(
        Path::new("dpkg-query"),
        &["-W", "mesa-va-drivers", "intel-media-va-driver"],
    )
    .unwrap_or_default();
    [nvidia, kernel, mesa]
        .iter()
        .flat_map(|text| text.lines())
        .collect::<Vec<_>>()
        .join("|")
}

fn channel(config: &Config, ffmpeg: PathBuf, ffprobe: PathBuf, stable: bool) -> Result<Channel> {
    let output = tool_output(&ffmpeg, &["-version"])
        .map_err(|error| format!("FFmpeg is unavailable. {error}"))?;
    tool_output(&ffprobe, &["-version"])
        .map_err(|error| format!("FFprobe is unavailable. {error}"))?;
    let version = output.lines().next().unwrap_or_default().to_owned();
    let driver = driver();
    let cache_name = if stable {
        "native_stable"
    } else {
        "native_prerelease"
    };
    let config_path = config.root.join("config.ini");
    let ini = Ini::parse(&fs::read_to_string(&config_path)?)?;
    let cache_key = format!("{cache_name}_identity");
    let identity = format!("{}|{}|{}", env!("CARGO_PKG_VERSION"), version, driver);
    let cached: Option<Capabilities> = (!driver.is_empty()
        && ini.get(CACHE, "cache_tag") == Some("1")
        && ini.get(CACHE, &cache_key) == Some(&identity))
    .then(|| {
        ini.get(CACHE, cache_name)
            .and_then(|value| serde_json::from_str(value).ok())
    })
    .flatten();
    let capabilities = match cached {
        Some(capabilities) => capabilities,
        None => {
            let capabilities = detect(&config.ini, &ffmpeg)?;
            let mut cache = ini.0.get(CACHE).cloned().unwrap_or_default();
            cache.insert("cache_tag".to_owned(), "1".to_owned());
            cache.insert(cache_key, identity);
            cache.insert(cache_name.to_owned(), serde_json::to_string(&capabilities)?);
            let mut block = format!("[{CACHE}]\n");
            for (key, value) in cache {
                block.push_str(&format!("{key}={value}\n"));
            }
            block.push('\n');
            let _ = config.save_section(CACHE, Some(&block));
            capabilities
        }
    };
    Ok(Channel {
        ffmpeg,
        ffprobe,
        version,
        capabilities,
    })
}

pub(crate) fn detect(ini: &Ini, ffmpeg: &Path) -> Result<Capabilities> {
    let encoders = tool_output(ffmpeg, &["-hide_banner", "-encoders"])?;
    let has_encoder = |id: &str| {
        encoders
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(id))
    };
    let mut capabilities = Capabilities {
        fdk: has_encoder("libfdk_aac"),
        ..Default::default()
    };
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        os => os,
    };
    let test_encode = |encoder: &str| {
        tool_output(
            ffmpeg,
            &[
                "-hide_banner",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=256x144:rate=24",
                "-frames:v",
                "3",
                "-c:v",
                encoder,
                "-f",
                "null",
                "-",
            ],
        )
        .is_ok()
    };
    for (section, properties) in &ini.0 {
        if let Some(encoder) = section.strip_prefix("Encoder: ")
            && properties
                .get("platforms")
                .is_some_and(|p| p.split(',').any(|p| p.trim() == platform))
            && has_encoder(encoder)
            && test_encode(encoder)
        {
            capabilities.encoders.push(encoder.to_owned());
        }
    }
    capabilities
        .encoders
        .sort_by_key(|id| !id.ends_with("_nvenc"));
    if capabilities
        .encoders
        .iter()
        .any(|encoder| encoder.ends_with("_nvenc"))
        && tool_output(
            ffmpeg,
            &[
                "-hide_banner",
                "-v",
                "error",
                "-init_hw_device",
                "cuda=cu:0",
                "-f",
                "lavfi",
                "-i",
                "color=size=128x128",
                "-frames:v",
                "1",
                "-f",
                "null",
                "-",
            ],
        )
        .is_ok()
    {
        let decoders = tool_output(ffmpeg, &["-hide_banner", "-decoders"])?;
        capabilities.cuvid = decoders
            .lines()
            .filter_map(|line| line.split_whitespace().nth(1))
            .filter(|id| id.ends_with("_cuvid"))
            .map(str::to_owned)
            .collect();
    }
    Ok(capabilities)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_tools_require_a_complete_managed_pair() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("ffmpeg-stable");
        fs::create_dir(&dir).unwrap();
        let pair = (
            dir.join(executable("ffmpeg")),
            dir.join(executable("ffprobe")),
        );
        fs::write(&pair.0, []).unwrap();
        fs::write(dir.join("release-tag"), "test").unwrap();
        assert!(stable_tools(true, root).is_err());
        fs::write(&pair.1, []).unwrap();
        assert_eq!(stable_tools(true, root).unwrap(), pair);
    }

    #[test]
    #[ignore = "downloads Jellyfin FFmpeg into a temporary managed installation"]
    fn downloaded_pair_runs_from_managed_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let ini = Ini::parse(include_str!("../config.ini")).unwrap();
        let release: Release = fetch(ini.required("App", "ffmpeg_release_api").unwrap()).unwrap();
        let suffix = ffmpeg_asset().unwrap();
        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name.ends_with(suffix))
            .unwrap();
        let folder = install_runtime(
            tmp.path(),
            "ffmpeg-stable",
            &release,
            asset,
            &["ffmpeg", "ffprobe"],
            &|msg| println!("{msg}"),
        )
        .unwrap();
        let (ffmpeg, ffprobe) = stable_tools(true, tmp.path()).unwrap();
        crate::encode::tests::check_remux(&ffmpeg, &ffprobe);
        for tool in [ffmpeg, ffprobe] {
            assert!(tool.is_absolute() && tool.starts_with(&folder));
            let info = tool_output(&tool, &["-version"]).unwrap();
            println!("{} {}", tool.display(), info.lines().next().unwrap());
        }
    }

    #[test]
    fn unchanged_release_skips_download_and_cache_rejects_changed_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let folder = root.join("rsgain");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("release-tag"), "v1").unwrap();
        fs::write(folder.join(executable("rsgain")), "binary").unwrap();
        let mut release = Release {
            tag_name: "v1".into(),
            draft: false,
            prerelease: false,
            assets: vec![],
        };
        let asset = Asset {
            name: "test".into(),
            browser_download_url: String::new(),
            size: 3,
            digest: Some(format!("sha256:{:x}", Sha256::digest(b"abc"))),
        };
        let install = |release: &Release| {
            install_runtime(root, "rsgain", release, &asset, &["rsgain"], &|_| {
                panic!("unexpected network request")
            })
        };
        assert_eq!(install(&release).unwrap(), folder);
        release.tag_name = "v2".into();
        assert!(install(&release).is_err());
        let archive = root.join("test");
        let cache = root.join("cache");
        fs::write(&archive, b"abc").unwrap();
        cache_archive(&archive, &cache).unwrap();
        restore_archive(&cache, &archive, &asset).unwrap();
        fs::write(&cache, b"xyz").unwrap();
        assert!(restore_archive(&cache, &archive, &asset).is_err());
    }

    #[test]
    fn urgent_policy_only_allows_exact_match() {
        let policy = "urgentUpdate=1\nminVersion=2.1.0";
        let check = |v| required_update(policy, &version(v).unwrap());
        assert_eq!(check("2.0.9").unwrap(), version("2.1.0"));
        assert_eq!(check("2.1.0").unwrap(), None);
        assert!(check("2.1.1").is_err());
        assert!(required_update("urgentUpdate=1", &version("1.0.0").unwrap()).is_err());
    }

    #[test]
    fn runtime_channels_only_differ_on_major_minor() {
        assert_eq!(major_minor("v7.1.1-1"), major_minor("v7.1.9-beta.3"));
        assert!(major_minor("v8.0.0-beta.1") > major_minor("v7.9.9-1"));
    }
}
