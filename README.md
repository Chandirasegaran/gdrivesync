# gdrive

Real-time Google Drive backup and two-way sync for Debian-based Linux (amd64),
written in Rust. Package name: `com.segar.gdrivesync`. Author: Chandirasegaran.

## Install

```bash
sudo apt install ./dist/com.segar.gdrivesync_0.2.0_amd64.deb
```

Then follow [docs/SETUP.md](docs/SETUP.md) to create your Google OAuth client
and sign in. Needs Ubuntu 24.04 / Pop!_OS 24.04 or newer, or Debian 13.

When upgrading, restart the running parts:

```bash
systemctl --user daemon-reload
```

```bash
systemctl --user restart gdrived
```

and quit gdrive from the tray, then open it again.

## Parts

| Program | What it does |
|---|---|
| `gdrived` | Background service (`systemd --user`) that does all syncing |
| `gdrive` | Window, tray icon and the tray panel (`--background`, `--flyout`, `--add <folder>`) |
| `gdrivectl` | Command line control; see `gdrivectl --help` |

## Features

- Choose folders; per folder **Backup** (upload only) or **Two-way sync**.
- Exclusions: gitignore-style, global, per folder, `.gdriveignore`, optional `.gitignore`.
- Real time: inotify for local changes, the Drive change feed for remote ones.
- Renames and moves are followed without re-uploading.
- Conflicts keep both versions. Deletions go to a trash, never permanent.
- Guards: large deletions wait for confirmation; a missing or unmounted folder
  stops syncing instead of deleting.
- Resumable uploads, bandwidth limits, pause, pause on metered networks.
- Google Docs appear as link files in two-way folders.
- Animated tray icon and a compact status panel. Refresh token kept in the keyring.

## Not done yet

- **Never run against real Google Drive.** Tests use an in-memory Drive and a
  local imitation of the API. Try it on a copy of unimportant files first.
- One Google account, My Drive only (no shared drives).
- No file-manager status icons, on-demand files or client-side encryption.
- Uploads interrupted by a restart start again from the beginning.
- Downloads keep the download time, not Drive's modification time.
- Executable bits and other permissions are not synced.
- Every change rescans the affected folders; very large trees will feel it.
- No apt repository; amd64 only.
- Wayland does not let an app place a window, so the tray panel opens wherever
  the desktop puts it. Stock GNOME needs the AppIndicator extension for a tray.

## Develop

The GUI needs GTK 4 and libadwaita headers. The container script provides them,
so nothing has to be installed on the host:

```bash
cargo test                      # everything except the GUI
packaging/docker/build.sh build -p gdrive
packaging/build-deb.sh          # dist/*.deb
target/debug/gdrived --demo     # in-memory Drive, for trying the UI
```

`--demo` owns the same D-Bus name as the real service, so stop that first or run
both under `dbus-run-session`.

[PLAN.md](PLAN.md) is the original design; this README describes what was built.

## License

Licensed under either of [Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
