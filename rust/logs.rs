use crate::{
    config::{self, Result},
    media::linked,
};
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::SystemTime,
};

static STARTUP: OnceLock<Mutex<File>> = OnceLock::new();

fn timestamp() -> String {
    humantime::format_rfc3339_millis(SystemTime::now()).to_string()
}

fn prepare(root: &Path, version: &str) -> Result<PathBuf> {
    let dir = root.join("logs");
    if let Ok(meta) = fs::symlink_metadata(&dir) {
        if linked(&meta) || !meta.is_dir() {
            return Err("Invalid logs directory".into());
        }
        let marker = dir.join(".app-version");
        if let Ok(old) = fs::read_to_string(marker)
            && old.parse::<semver::Version>().is_ok()
            && old != version
        {
            fs::remove_dir_all(&dir)?;
        }
    }
    fs::create_dir_all(&dir)?;
    config::write_atomic(&dir.join(".app-version"), version)?;
    Ok(dir)
}

pub fn create(dir: &Path, kind: &str) -> std::io::Result<File> {
    let stamp = timestamp().replace(':', "-");
    for n in 0..1000 {
        let path = dir.join(format!("{kind}-{stamp}-{}-{n}.log", std::process::id()));
        match File::create_new(path) {
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            result => return result,
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

pub fn start(root: &Path) {
    let version = env!("CARGO_PKG_VERSION");
    if let Ok(dir) = prepare(root, version)
        && let Ok(file) = create(&dir, "startup")
    {
        let _ = STARTUP.set(Mutex::new(file));
        app(format!(
            "EA Media Tools {version} {} {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            app(info);
            previous(info);
        }));
    }
}

pub fn line(mut file: &File, message: impl std::fmt::Display) {
    let _ = writeln!(file, "{} {message}", timestamp());
}

pub fn app(message: impl std::fmt::Display) {
    if let Some(file) = STARTUP.get()
        && let Ok(file) = file.lock()
    {
        line(&file, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn logs_persist_only_for_current_version() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = prepare(tmp.path(), "1.0.0").unwrap();
        for kind in ["startup", "conversion", "conversion"] {
            line(&create(&dir, kind).unwrap(), "test");
        }
        prepare(tmp.path(), "1.0.0").unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 4);
        prepare(tmp.path(), "1.0.1").unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }
}
