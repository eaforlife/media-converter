fn main() {
    #[cfg(windows)]
    windows_version_info();
}

#[cfg(windows)]
fn windows_version_info() {
    use std::{env, fs, path::PathBuf};

    let major = env!("CARGO_PKG_VERSION_MAJOR");
    let minor = env!("CARGO_PKG_VERSION_MINOR");
    let patch = env!("CARGO_PKG_VERSION_PATCH");
    let version = env!("CARGO_PKG_VERSION");
    let resource = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("application.rc");
    let icon = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("rust/electron.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    let icon = icon.to_string_lossy().replace('\\', "\\\\");
    let definition = format!(
        r#"
LANGUAGE 9, 1
1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILETYPE 1
{{
    BLOCK "StringFileInfo"
    {{
        BLOCK "040904B0"
        {{
            VALUE "FileDescription", "EA Media Tools"
            VALUE "FileVersion", "{version}"
            VALUE "OriginalFilename", "ea-media-tools.exe"
            VALUE "ProductName", "EA Media Tools"
            VALUE "ProductVersion", "{version}"
            VALUE "SquirrelAwareVersion", "1"
        }}
    }}
    BLOCK "VarFileInfo"
    {{
        VALUE "Translation", 0x0409, 1200
    }}
}}
"#,
    );
    fs::write(&resource, definition).unwrap();
    embed_resource::compile(resource, embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
