use crate::{
    config::{self, CACHE, Ini, PERSONAL, Result},
    media::linked,
    process::{capture, command},
};
use semver::Version;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub fn updater(executable: &Path) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let directory = executable.parent()?;
    install_version(directory.file_name()?.to_str()?)?;
    let update = directory.parent()?.join("Update.exe");
    update.is_file().then_some(update)
}

fn install_version(name: &str) -> Option<Version> {
    name.strip_prefix("app-")?.parse().ok()
}

pub fn installer_event(executable: &Path) -> bool {
    let event = std::env::args().nth(1);
    let flag = match event.as_deref() {
        Some("--squirrel-install" | "--squirrel-updated") => "--createShortcut",
        Some("--squirrel-uninstall") => "--removeShortcut",
        Some("--squirrel-obsolete") => return true,
        _ => return false,
    };
    if let Some(updater) = updater(executable) {
        if flag == "--createShortcut" {
            // Squirrel may retire the previous install before the first interactive launch.
            let _ = prepare_install(executable, false);
            let path = executable.with_file_name("resources").join("config.ini");
            if let Ok(text) = fs::read_to_string(&path) {
                let _ = config::write_atomic(&path, &config::replace_section(&text, CACHE, None));
            }
        }
        let _ = capture(
            command(updater).arg(format!(
                "{flag}={}",
                executable.file_name().unwrap_or_default().to_string_lossy()
            )),
            Duration::from_secs(15),
        );
    }
    true
}

pub fn cleanup(executable: &Path) -> Result<Vec<String>> {
    prepare_install(executable, true)
}

fn prepare_install(executable: &Path, remove_old: bool) -> Result<Vec<String>> {
    let Some(update) = updater(executable) else {
        return Ok(Vec::new());
    };
    let active = executable
        .parent()
        .ok_or("Missing active install folder")?
        .canonicalize()?;
    let root = update
        .parent()
        .ok_or("Missing installation root")?
        .canonicalize()?;
    if active.parent() != Some(&root) {
        return Err("Active installation is outside its update folder".into());
    }
    let current = install_version(
        active
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default(),
    )
    .ok_or("Invalid active version")?;
    let previous = previous_installs(
        &root,
        &active,
        &current,
        executable.file_name().unwrap_or_default(),
    )?;
    let resources = active.join("resources");
    if !real_directory(&resources, &active) {
        return Err("Could not validate the active resources directory".into());
    }
    reuse_tools(&resources, &previous)?;
    if !remove_old {
        return Ok(Vec::new());
    }
    let marker = resources.join("rust-storage-version");
    if fs::read_to_string(&marker).ok().as_deref() != Some(&current.to_string()) {
        migrate(&resources, &previous)?;
        config::write_atomic(&marker, &current.to_string())?;
    }
    let mut messages = Vec::new();
    for (_, path) in previous {
        if !real_directory(&path, &root) || path == active {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => messages.push(format!("Removed {}", path.display())),
            Err(error) => messages.push(format!(
                "Could not remove {}. Will retry on next start. {error}",
                path.display()
            )),
        }
    }
    Ok(messages)
}

fn real_directory(path: &Path, parent: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir() && !linked(&metadata))
        && path
            .canonicalize()
            .is_ok_and(|resolved| resolved == path && resolved.parent() == Some(parent))
}

fn previous_installs(
    root: &Path,
    active: &Path,
    current: &Version,
    executable: &std::ffi::OsStr,
) -> Result<Vec<(Version, PathBuf)>> {
    let mut previous = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let Some(version) = install_version(&entry.file_name().to_string_lossy()) else {
            continue;
        };
        if version >= *current
            || path == active
            || !real_directory(&path, root)
            || !path.join(executable).is_file()
        {
            continue;
        }
        let resources = path.join("resources");
        if !real_directory(&resources, &path) {
            continue;
        }
        let path_config = resources.join("config.ini");
        if fs::symlink_metadata(&path_config).is_ok_and(|meta| meta.is_file() && !linked(&meta))
            && fs::read_to_string(path_config)
                .ok()
                .and_then(|text| Ini::parse(&text).ok())
                .is_some_and(|ini| ini.get("App", "name") == Some("EA Media Tools"))
        {
            previous.push((version, path));
        }
    }
    previous.sort_by(|left, right| right.0.cmp(&left.0));
    Ok(previous)
}

// Keep the original usable until Squirrel finishes. Hard links retain the same
// file data when the old directory is deleted, including DLLs and support files.
fn stage_tree(source: &Path, target: &Path) -> Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let destination = target.join(entry.file_name());
        let metadata = fs::symlink_metadata(&path)?;
        if linked(&metadata) {
            return Err("Linked runtime entry".into());
        }
        if metadata.is_dir() {
            fs::create_dir(&destination)?;
            stage_tree(&path, &destination)?;
        } else if metadata.is_file() {
            if fs::hard_link(&path, &destination).is_err() {
                fs::copy(&path, &destination)?;
            }
        } else {
            return Err("Unsupported runtime entry".into());
        }
    }
    Ok(())
}

fn reuse_tools(resources: &Path, previous: &[(Version, PathBuf)]) -> Result<()> {
    let target = resources.join("lib");
    if !target.exists() {
        fs::create_dir(&target)?;
    }
    if !real_directory(&target, resources) {
        return Err("Invalid runtime directory".into());
    }
    for (_, install) in previous {
        let old = install.join("resources");
        let lib = old.join("lib");
        if !real_directory(&lib, &old) {
            continue;
        }
        for (channel, tools) in [
            ("ffmpeg-stable", &["ffmpeg.exe", "ffprobe.exe"][..]),
            ("ffmpeg-unstable", &["ffmpeg.exe", "ffprobe.exe"][..]),
            ("rsgain", &["rsgain.exe"][..]),
            ("ccextractor", &["ccextractor.exe"][..]),
        ] {
            let source = lib.join(channel);
            let destination = target.join(channel);
            if destination.try_exists()? || !real_directory(&source, &lib) {
                continue;
            }
            let regular = |name: &str| {
                fs::symlink_metadata(source.join(name))
                    .is_ok_and(|meta| meta.is_file() && !linked(&meta) && meta.len() > 0)
            };
            if !regular("release-tag") || !tools.iter().all(|name| regular(name)) {
                continue;
            }
            let stage = tempfile::tempdir_in(&target)?;
            stage_tree(&source, stage.path())?;
            fs::rename(stage.path(), destination)?;
        }
    }
    Ok(())
}

fn migrate(resources: &Path, previous: &[(Version, PathBuf)]) -> Result<()> {
    let config_path = resources.join("config.ini");
    let text = fs::read_to_string(&config_path)?;
    let mut text = config::replace_section(&text, CACHE, None);
    let configs = previous.iter().map(|(_, path)| path.join("resources"));
    for old in configs.clone() {
        let contents = fs::read_to_string(old.join("config.ini"))?;
        if let Some(personalized) = config::raw_section(&contents, PERSONAL) {
            config::settings(&Ini::parse(personalized)?)?;
            text = config::replace_section(&text, PERSONAL, Some(personalized));
            break;
        }
    }
    let custom = resources.join("custom_preset.ini");
    if !custom.exists() {
        for old in configs {
            let path = old.join("custom_preset.ini");
            if !path.exists() {
                continue;
            }
            if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() && !linked(&meta)) {
                return Err(format!("Could not validate {}", path.display()).into());
            }
            let contents = fs::read_to_string(path)?;
            Ini::parse(&contents)?;
            config::write_atomic(&custom, &contents)?;
            break;
        }
    }
    config::write_atomic(&config_path, &text)
}

pub fn install_update(
    executable: &Path,
    repository: &str,
    required: Option<&Version>,
) -> Result<()> {
    let updater = updater(executable).ok_or("Install the latest version from the releases page")?;
    if !repository.split('/').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    }) || repository.split('/').count() != 2
    {
        return Err("Invalid update repository".into());
    }
    let release = required.map_or_else(
        || "latest/download".to_owned(),
        |v| format!("download/v{v}"),
    );
    let url = format!("https://github.com/{repository}/releases/{release}");
    let output = capture(
        command(&updater).args(["--update", &url]),
        Duration::from_secs(300),
    )?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    let current = install_version(
        executable
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or_default(),
    )
    .ok_or("Invalid installed version")?;
    let root = updater
        .parent()
        .ok_or("Missing installation root")?
        .canonicalize()?;
    let executable_name = executable
        .file_name()
        .ok_or("Missing executable filename")?;
    let mut updated = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let path = entry.path();
        if let Some(version) = install_version(&entry.file_name().to_string_lossy())
            && version > current
            && required.is_none_or(|target| target == &version)
            && real_directory(&path, &root)
            && path.join(executable_name).is_file()
        {
            updated.push((version, path));
        }
    }
    let (_, directory) = updated
        .into_iter()
        .max_by(|left, right| left.0.cmp(&right.0))
        .ok_or("No newer installation is available")?;
    if !directory.join("resources").join("config.ini").is_file() {
        return Err("Updated app resources are missing".into());
    }
    // Squirrel waits for the calling instance before launching the new version.
    command(updater)
        .arg("--processStartAndWait")
        .arg(executable_name)
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_only_older_sibling_installs_for_this_app() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        for name in [
            "app-3.0.1",
            "app-3.0.2-beta.1",
            "app-3.0.2",
            "app-3.0.3",
            "library",
        ] {
            let folder = root.join(name);
            fs::create_dir_all(folder.join("resources")).unwrap();
            fs::write(folder.join("ea-media-tools.exe"), "").unwrap();
            fs::write(
                folder.join("resources/config.ini"),
                "[App]\nname=EA Media Tools\n",
            )
            .unwrap();
        }
        fs::create_dir_all(root.join("app-1.0.1/resources")).unwrap();
        let previous = previous_installs(
            &root,
            &root.join("app-3.0.2"),
            &Version::new(3, 0, 2),
            "ea-media-tools.exe".as_ref(),
        )
        .unwrap();
        let names: Vec<_> = previous
            .iter()
            .map(|(_, path)| path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["app-3.0.2-beta.1", "app-3.0.1"]);
    }

    #[test]
    fn update_reuses_complete_channels_without_overwriting_current_tools() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let old = root.join("app-1.0.0");
        let new = root.join("app-1.1.0/resources");
        let lib = old.join("resources/lib");
        fs::create_dir_all(&new).unwrap();
        for name in [
            "ffmpeg-stable",
            "ffmpeg-unstable",
            "rsgain",
            "ccextractor",
            "other",
        ] {
            let dir = lib.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("release-tag"), "v1").unwrap();
            fs::write(dir.join("helper.dll"), "support").unwrap();
            let exe = if name.starts_with("ffmpeg") {
                "ffmpeg"
            } else {
                name
            };
            fs::write(dir.join(format!("{exe}.exe")), "tool").unwrap();
        }
        fs::write(lib.join("ffmpeg-stable/ffprobe.exe"), "probe").unwrap();
        let previous = [(Version::new(1, 0, 0), old)];
        reuse_tools(&new, &previous).unwrap();
        let active = new.join("lib");
        for name in ["ffmpeg-stable", "rsgain", "ccextractor"] {
            assert_eq!(
                fs::read_to_string(active.join(name).join("helper.dll")).unwrap(),
                "support"
            );
            assert_eq!(
                fs::read_to_string(active.join(name).join("release-tag")).unwrap(),
                "v1"
            );
        }
        assert!(!active.join("ffmpeg-unstable").exists());
        assert!(!active.join("other").exists());
        config::write_atomic(&active.join("rsgain/release-tag"), "v2").unwrap();
        reuse_tools(&new, &previous).unwrap();
        assert_eq!(
            fs::read_to_string(active.join("rsgain/release-tag")).unwrap(),
            "v2"
        );
        assert_eq!(
            fs::read_to_string(lib.join("rsgain/release-tag")).unwrap(),
            "v1"
        );
    }

    #[test]
    fn migrates_personalized_defaults_and_named_presets_before_cleanup() {
        let temporary = tempfile::tempdir().unwrap();
        let old = temporary.path().join("app-3.0.0");
        let new = temporary.path().join("resources");
        fs::create_dir_all(old.join("resources")).unwrap();
        fs::create_dir_all(&new).unwrap();
        let personalized = "[Personalized Defaults]\r\ndefaults_tag=1\r\nsettings_json=e30=\r\n";
        fs::write(old.join("resources/config.ini"), personalized).unwrap();
        let custom = "[My Preset]\nquality=28\n";
        fs::write(old.join("resources/custom_preset.ini"), custom).unwrap();
        fs::write(
            new.join("config.ini"),
            include_str!("../config.ini").to_owned() + "\n[System Capability Cache]\ncache_tag=1\n",
        )
        .unwrap();
        migrate(&new, &[(Version::new(3, 0, 0), old)]).unwrap();
        let contents = fs::read_to_string(new.join("config.ini")).unwrap();
        assert!(contents.contains(personalized));
        assert!(!contents.contains(CACHE));
        assert_eq!(
            fs::read_to_string(new.join("custom_preset.ini")).unwrap(),
            custom
        );
    }

    #[test]
    #[cfg(windows)]
    fn startup_removes_verified_older_install_after_migration() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        fs::write(root.join("Update.exe"), "").unwrap();
        let executable = "ea-media-tools.exe";
        let config = include_str!("../config.ini");
        for name in ["app-3.0.0", "app-3.0.1", "app-3.0.2"] {
            let folder = root.join(name);
            fs::create_dir_all(folder.join("resources")).unwrap();
            fs::write(folder.join(executable), "").unwrap();
            fs::write(folder.join("resources/config.ini"), config).unwrap();
        }
        fs::write(
            root.join("app-3.0.0/resources/custom_preset.ini"),
            "[Mine]\nquality=29\n",
        )
        .unwrap();
        let current = root.join("app-3.0.1");
        let actions = cleanup(&current.join(executable)).unwrap();
        assert_eq!(actions.len(), 1);
        assert!(!root.join("app-3.0.0").exists());
        assert!(root.join("app-3.0.2").is_dir());
        assert!(current.join("resources/custom_preset.ini").is_file());
        assert!(cleanup(&current.join(executable)).unwrap().is_empty());
    }
}
