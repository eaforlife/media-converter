# EA Media Tools

EA Media Tools is a native Rust desktop video and audio converter powered by Jellyfin FFmpeg. It converts video and audio, processes subtitles and metadata, and can use supported hardware encoders or the CPU.

## Download

Get the latest installer or package from the [GitHub Releases page](https://github.com/eaforlife/media-converter/releases). Choose the download for your operating system and processor. The `.nupkg` and `RELEASES` files are used by the Windows updater.

## Install

### Windows

Download and run the x64 `Setup.exe`. The installer is unsigned, so Windows SmartScreen may ask you to confirm that you trust the download. Uninstall from **Settings > Apps > Installed apps > EA Media Tools**.

### macOS

Download the `darwin-arm64` ZIP for Apple silicon or `darwin-x64` for Intel. Extract it and move **EA Media Tools.app** into **Applications**. The app is unsigned and not notarized; Control-click it and choose **Open** on first launch if Gatekeeper blocks it.

### Debian and Ubuntu

Install the downloaded `.deb` package, for example:

```bash
sudo apt install ./ea-media-tools_4.0.2-amd64.deb
```

Use the package ending in `arm64.deb` on ARM64 systems. Remove the app with `sudo apt remove ea-media-tools`.

## System requirements

- Windows 11 (x64), macOS (Intel or Apple silicon), or Debian/Ubuntu Linux (amd64 or arm64).
- Internet access for first-launch setup and application/runtime update checks.
- A supported GPU is recommended for hardware acceleration. CPU video processing is available when hardware acceleration is disabled.

For first-launch behavior, preset and configuration details, and supported hardware encoders, see the [EA Media Tools technical guide](https://github.com/eaforlife/eajelly#ea-media-tools).

## Development

Packaged builds verify the update policy online before startup. When urgent updates are enabled, the installed version must match the published version. Settings shows the active Jellyfin FFmpeg path. Packaged builds use the app?s own downloaded tools.

Use **Settings ? Open logs folder** for timestamped startup and conversion logs. Logs include local paths, media details and FFmpeg diagnostics. Review them before sharing. The app removes previous logs on version changes.

The desktop app builds with stable Rust. For development, put FFmpeg and FFprobe on PATH or set `EA_FFMPEG_PATH` and `EA_FFPROBE_PATH`.

```bash
cargo run --locked
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --locked -- --ignored
```

Node.js 24 is only required for Windows installer packaging. Run `npm ci --ignore-scripts` and `npm run make` on x64 Windows.

## Licensing

EA Media Tools source code is available under the [MIT License](LICENSE). Downloaded Jellyfin FFmpeg, rsgain, and CCExtractor binaries remain under their upstream licenses. See [Third-party software notices](THIRD_PARTY_NOTICES.md) for details.

Development of this project includes generative AI assistance. See the [AI Assistance Disclosure](AI_DISCLOSURE.md) for its scope and limitations.
