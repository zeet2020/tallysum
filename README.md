# TallySum

Save checksums of a file or folder, then check later, on any machine, what is changed,
missing, new or moved.

| Generate | Validate |
|---|---|
| ![Generate tab listing checksums](docs/generate.png) | ![Validate tab with a passed check](docs/validate.png) |

## Download

From [Releases](https://github.com/zeet2020/tallysum/releases):

- **Linux:** `.AppImage` (Ubuntu 24.04, Debian 13 or newer), or the plain `linux_amd64` program
  if `libwebkit2gtk-4.1-0` is installed. Run `chmod +x` on it first.
- **Windows:** `setup.exe`, or `portable.exe` without installing. They are not signed, so Windows may warn.

## Use

1. **Generate:** pick a file or folder, press Run, save the checksum file.
2. **Validate:** on the other machine, pick the copy and the checksum file, press Run.

BLAKE3 is the fastest choice. SHA-256 files also work with `sha256sum -c`. Links and empty
folders are not checked.

## Build

Needs Rust, Node and the [Tauri system libraries](https://tauri.app/start/prerequisites/).

```sh
npx @tauri-apps/cli@2 build
cd src-tauri && cargo test --release
```

## License

[MIT](LICENSE). Licenses of the libraries inside are listed in each release.
