import { execFileSync } from 'node:child_process';
import { copyFile, mkdir } from 'node:fs/promises';
import path from 'node:path';
import { createWindowsInstaller } from 'electron-winstaller';

if (process.platform !== 'win32' || process.arch !== 'x64') {
  throw new Error('The Windows installer requires an x64 Windows build host');
}
const { packages } = JSON.parse(execFileSync('cargo', ['metadata', '--locked', '--no-deps', '--format-version', '1'], { encoding: 'utf8' }));
const version = packages.find((pkg) => pkg.name === 'ea-media-tools').version;
const input = path.resolve('target', 'release');
const stage = path.resolve('out', 'rust-windows-x64');
const resources = path.join(stage, 'resources');
process.env.SQUIRREL_TEMP ??= path.resolve('out', 'squirrel-build-temp');
await mkdir(resources, { recursive: true });
await copyFile(path.join(input, 'ea-media-tools.exe'), path.join(stage, 'ea-media-tools.exe'));
await copyFile('LICENSE', path.join(stage, 'LICENSE'));
await Promise.all(['config.ini', 'presets.ini', 'THIRD_PARTY_NOTICES.md'].map((name) => copyFile(name, path.join(resources, name))));

await createWindowsInstaller({
  appDirectory: stage,
  outputDirectory: path.resolve('out', 'native-release', 'windows-x64'),
  usePackageJson: false,
  nuspecTemplate: path.resolve('scripts', 'native-windows.nuspec.template'),
  title: 'EA Media Tools',
  name: 'ea_media_tools_x64',
  authors: 'EA For Life',
  description: 'Desktop video and audio converter',
  exe: 'ea-media-tools.exe',
  version,
  noMsi: true,
  noDelta: true,
  setupExe: 'EA-Media-Tools-' + version + '-x64-Setup.exe',
  ...(process.env.WINDOWS_CERTIFICATE_FILE && process.env.WINDOWS_CERTIFICATE_PASSWORD ? {
    certificateFile: process.env.WINDOWS_CERTIFICATE_FILE,
    certificatePassword: process.env.WINDOWS_CERTIFICATE_PASSWORD,
  } : {}),
});
