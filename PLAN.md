# Google Drive Backup and Sync Client for Linux: Implementation Plan

The project folder is empty, so this is a new design. I checked the machine first, and four things changed the plan:

- **Your own desktop is COSMIC** on Pop!_OS 26.04, not GNOME, KDE or XFCE. I treat COSMIC as a main test target alongside the other three.
- **Rust 1.100.1 is installed.**
- **The GTK4 and libadwaita developer packages are not installed** (`libgtk-4-dev`, `libadwaita-1-dev`). You need them before building the GUI.
- **The kernel allows 274,998 file watches per user.** This is the inotify limit that matters for folder watching.

Working names used below:
- `gdrive-syncd` is the background service (the daemon).
- `gdrive-sync` is the window and tray icon (the GUI).
- `gdrive-sync-ctl` is a command-line tool.
- The app ID and D-Bus name is `io.github.OWNER.GdriveSync`. Replace OWNER with your account name.

On naming: Google's brand rules don't allow "Google" as a prominent part of a third-party app's name. Pick the final name before you publish anything.

---

## 0. Key decisions

| Decision | Choice |
|---|---|
| Process model | A daemon under `systemd --user` does all syncing. A separate GUI and tray process talks to it over the D-Bus session bus. |
| Async runtime | `tokio` (multi-thread). Blocking work such as hashing and SQLite runs in dedicated thread pools. |
| IPC | `zbus` 5, pure Rust. It is also used for NetworkManager, UPower, logind, notifications, the Secret Service and the tray. |
| GUI | `gtk4` + `libadwaita` + `relm4`. The tray uses `ksni`. |
| State | Per account, one SQLite file through `rusqlite` (bundled, WAL mode). A single writer thread does all writes. |
| Drive client | A thin client written by hand on `reqwest` (rustls). The generated `google-drive3` crate is not used. |
| Auth | Desktop OAuth with PKCE and a loopback redirect, using the `oauth2` crate. Tokens are kept in the Secret Service through `keyring`, using its zbus backend. |
| Scope / client ID | v1: you bring your own Desktop OAuth client and use the full `drive` scope. Section 3.3 explains why. |
| Remote change detection | Poll `changes.list` every 15–60 s, adjusted to activity. Push notifications (`changes.watch`) need a public HTTPS webhook, which a desktop app can't host. |
| Local change detection | `notify` + `notify-debouncer-full`. One non-recursive watch per directory, skipping ignored directories. A periodic full rescan backs this up. |
| Packaging | One `.deb` built with `cargo-deb`, published to a signed apt repository built with `aptly`. |

---

## 1. Product scope and features

### 1.1 Concepts

- **Account**: one Google identity. It has its own tokens, its own SQLite database and its own Drive change cursor(s).
- **Sync root** (a "folder pair"): one local directory linked to one Drive folder (in My Drive or a shared drive). Each root has these settings:
  - **mode**: one of
    - `Backup`: upload only; the local copy is the master.
    - `TwoWay`: changes flow both ways.
    - `DownloadOnly`: a mirror of Drive. This comes later.
  - **ignore rules**
  - **deletion policy**
  - **Google Docs policy**
  - **selective-sync exclusions**: Drive folder IDs to leave out (TwoWay only).
  - **paused** flag
- **Default Drive location for backups**: `My Drive/Backups/<hostname>/<folder name>`. You can change it. The Drive web UI's "Computers" section can't be written through the API; only Google's own client can create it.

### 1.2 Feature table

| Feature | MVP (0.1) | v1.0 | Later |
|---|---|---|---|
| First-run setup: OAuth client, sign in, choose folders, exclusions, summary | Yes | Polished, with a size estimate and a quota check | |
| Local folder picker (GTK `FileDialog`, which uses the desktop's file-chooser portal and works on COSMIC) | Yes | | |
| Drive folder picker (tree loaded on demand through the daemon) | Basic | Yes | |
| Ignore rules: built-in, global, per root, `.gdriveignore` files, optional respect for `.gitignore`, size limit, hidden-files toggle | Yes | Rule editor with a live "what gets excluded" preview | |
| Backup mode (upload only) | Yes | | |
| Two-way mode | | Yes | |
| Download-only mirror mode | | | Yes |
| Selective sync (leave out Drive subfolders) | | Yes | |
| Real-time local changes (inotify, debounced) | Yes | | |
| Real-time remote changes (`changes.list` polling) | Only to spot remote edits/deletes of backed-up files | Full | |
| Pause/resume: everything or one root; for 1 h, 8 h or until resumed | Yes | | |
| Bandwidth limits (upload and download, in KiB/s) | | Yes | Schedules |
| Conflicts: keep both, with a conflict-copy name and a GUI to resolve | | Yes | |
| Safe deletes: local→Drive goes to Drive trash; Drive→local goes to the desktop trash | Yes for the Drive side | Yes | |
| Mass-delete guard and unmounted-root guard | Yes | | |
| Versions: Drive keeps revisions (about 30 days / 100 for binary files); a "keep forever" option on selected files | | Shows revisions | Restore UI |
| Large resumable uploads/downloads that survive a restart | Yes | | |
| Google Docs/Sheets/Slides | Skipped and logged | Link files by default; optional one-way export snapshots | |
| Drive shortcuts | Skipped | Shortcuts to files become link files | Follow folder shortcuts |
| Symlinks | Skipped and logged; never followed | Optional "upload target content" per root | |
| POSIX mode bits | | The executable bit is stored in `appProperties` | |
| Extended attributes (xattrs) | | | Yes |
| Desktop notifications (conflicts, errors, quota, mass delete) | Yes | Action buttons | |
| Activity log (searchable, CSV export) | Basic | Yes | |
| Quota display | Yes | | |
| Metered-network and battery awareness | | Yes | |
| Multiple accounts | | Yes | |
| Shared drives | | Yes | |
| Start at login (daemon and tray) | Yes | | |
| Command-line tool | | Yes | |
| File-manager status icons (Dolphin, Nemo, Nautilus, COSMIC Files) | | | Yes, each one needs checking (§4.4) |
| On-demand files that download when opened (FUSE) | | | Stretch goal |
| Client-side encryption | | | Stretch goal (Backup mode only) |
| Flatpak; translations (gettext) | | | Yes |

### 1.3 Default exclusions

Each rule can be turned off.

- **Always excluded, cannot be turned off**: the app's own `.gdrive-sync/` folder, `*.gdsync-tmp`, and the files the app itself writes for Google Docs.
- **Editor and temporary noise**: `*~`, `.*.swp`, `.*.swx`, `.~lock.*#`, `~$*`, `.goutputstream-*`, `*.part`, `*.crdownload`, `.Trash-*/`, `.directory`.
- **Developer folders**, on by default with presets: `node_modules/`, `.venv/`, `venv/`, `__pycache__/`, `.tox/`, `target/` (only when `Cargo.toml` is next to it), `.gradle/`, `.cache/`, `.next/`, `dist/`, `build/` (off by default), `.git/` (asked during setup).
- **Optional**: honour `.gitignore` files inside the synced tree.

---

## 2. Architecture

### 2.1 Processes

```
┌───────────── user session ─────────────────────────────────────────┐
│  gdrive-sync (GUI + tray)  ── D-Bus session bus ──  gdrive-syncd     │
│   gtk4/adw/relm4, ksni           io.github.OWNER.GdriveSync1         │
│   started via XDG autostart       systemd --user unit (Type=notify)  │
│                                   + D-Bus activation                  │
│  gdrive-sync-ctl (CLI) ─────────────┘                                │
│                                                                      │
│  gdrive-syncd ── zbus ──> NetworkManager (Metered, Connectivity)     │
│               ── zbus ──> UPower (OnBattery), logind (PrepareForSleep)│
│               ── zbus ──> Secret Service (tokens), Notifications      │
│               ── HTTPS ─> Google OAuth + Drive v3                     │
└──────────────────────────────────────────────────────────────────────┘
```

- **The daemon owns everything**: tokens, the database, the watcher, the sync engine and the OAuth loopback listener. Tokens never pass through the GUI. Quitting the GUI does not stop syncing.
- **Autostart is split so only one copy of each process ever runs**:
  - The daemon is started by systemd only. It is enabled for that user when they finish setup (`systemctl --user enable --now`, done through the systemd D-Bus API). D-Bus activation (`SystemdService=gdrive-syncd.service`) also starts it on demand.
  - The GUI starts at login through `~/.config/autostart/<appid>.desktop` with `--background`, which starts it straight to the tray. The GUI writes this file when you turn on "Start at login".
  - The GUI never launches the daemon binary itself.
  - Both processes are single-instance. The daemon holds a well-known D-Bus name. The GUI is a `GtkApplication`, which is unique by app ID.

### 2.2 Directory tree

```
Gdrive-Sync/
├── Cargo.toml                 # [workspace], shared deps, lints, profile.release (lto="thin", codegen-units=1, strip)
├── rust-toolchain.toml        # pin 1.100
├── deny.toml                  # cargo-deny: licenses, advisories, bans
├── .github/workflows/{ci.yml,release.yml}
├── crates/
│   ├── gds-core/              # domain types, config (TOML), ignore engine, path/name sanitising, errors
│   ├── gds-drive/             # Drive v3 client, OAuth, token store, rate limiter, upload/download
│   ├── gds-state/             # SQLite schema, migrations, single-writer actor, read repos
│   ├── gds-watch/             # watcher manager, watch budget, scanner, expected-event filter
│   ├── gds-engine/            # reconciler, planner, op queue, executor, conflict & delete policy
│   ├── gds-ipc/               # zbus interface definitions + generated proxies + wire DTOs
│   ├── gds-sysint/            # NetworkManager/UPower/logind/notifications/systemd-user helpers
│   ├── gdrive-syncd/          # bin: daemon (wires actors, sd-notify, signal handling)
│   ├── gdrive-sync/           # bin: GUI + tray (relm4 components)
│   ├── gdrive-sync-ctl/       # bin: CLI (clap)
│   └── gds-testkit/           # FakeDrive (in-memory DriveApi), MemFs, axum fake Drive HTTP server, generators
├── fuzz/                      # cargo-fuzz targets: ignore parser, name sanitiser, change-feed decoder
├── tests/e2e/                 # real-fs + fake-HTTP-Drive end-to-end and soak harness
├── data/
│   ├── io.github.OWNER.GdriveSync.desktop
│   ├── io.github.OWNER.GdriveSync.metainfo.xml
│   ├── icons/hicolor/{scalable,symbolic}/apps/…  + tray state icons (idle/syncing/paused/error/offline)
│   ├── systemd/gdrive-syncd.service
│   ├── dbus/io.github.OWNER.GdriveSync1.service
│   └── autostart/io.github.OWNER.GdriveSync.desktop   # template copied to ~/.config/autostart
├── packaging/debian/{postinst,prerm,postrm,copyright}   # consumed by cargo-deb
├── fm-extensions/             # later: nautilus-python, nemo-python, Dolphin KOverlayIconPlugin (C++)
├── xtask/                     # cargo xtask: dist-deb, lint-deb, gen-icons, release
└── docs/{ARCHITECTURE.md,BYO_CLIENT_ID.md,SYNC_SEMANTICS.md}
```

How the crates depend on each other:
- `gds-core` sits at the bottom.
- `gds-drive`, `gds-state` and `gds-watch` depend on `gds-core`.
- `gds-engine` depends on those three.
- `gds-ipc` depends only on `gds-core`, so the GUI never links the engine.

### 2.3 Crates

| Area | Crate | Why |
|---|---|---|
| Runtime | `tokio` (rt-multi-thread, fs, sync, time, signal, macros), `tokio-util` (CancellationToken), `futures` | Standard; the zbus and reqwest ecosystems are built on it |
| D-Bus | `zbus` 5 (tokio feature), `zvariant` | Pure Rust, no libdbus; macros for both server interfaces and client proxies |
| HTTP | `reqwest` (rustls-tls-native-roots, http2, stream, json, gzip) | Streaming bodies are needed for throttled, resumable transfers; no OpenSSL dependency |
| OAuth | `oauth2` 5 | Handles PKCE, CSRF state and token refresh |
| Loopback listener | `axum` (one route) bound to `127.0.0.1:0` | Already used for the fake Drive server, so no extra stack |
| Opening the browser / portals | `ashpd` (OpenURI, Background, FileChooser) | Works in the same way on GNOME, KDE, COSMIC and XFCE, and inside Flatpak |
| Secrets | `keyring` 3 (`async-secret-service`, `tokio`, `crypto-rust`), `secrecy` | Secret Service over zbus without libsecret; covers gnome-keyring, KWallet 6 and KeePassXC; `secrecy` keeps values out of `Debug` output and wipes them when dropped |
| Database | `rusqlite` (bundled, `modern_sqlite`), `rusqlite_migration` | Synchronous and simple; one writer thread avoids SQLITE_BUSY; bundling avoids distro version differences; sqlx's async adds nothing for an embedded database |
| Watching | `notify` 8 + `notify-debouncer-full` | Debouncing, pairing of rename events and a file-ID cache; overflow comes through as a `Rescan` flag |
| Ignore rules and scanning | `ignore` (`gitignore::GitignoreBuilder`, `WalkBuilder` parallel walker) | Gitignore matching exactly as git does, plus a fast parallel tree walk that respects the rules |
| Hashing | `md-5` | Drive gives `md5Checksum` for every binary file, so one hash serves both comparison and move detection |
| File operations | `rustix` (statx, `renameat2` NOREPLACE, fsync), `filetime`, `trash` | Atomic, no-overwrite renames; nanosecond timestamps; desktop trash that follows the freedesktop spec, including trash on other mounts |
| Rate and bandwidth limits | `governor` | Token buckets for API calls per second and bytes per second |
| Retries | `backon` | Exponential backoff with jitter, written as async combinators |
| Config | `serde`, `toml`, `directories` | XDG paths for config, data, state and cache |
| Logging | `tracing`, `tracing-subscriber`, `tracing-journald`, `tracing-appender` | Structured logs to the journal plus a rotating file |
| systemd | `sd-notify` | Readiness signal and watchdog |
| Notifications | `notify-rust` (zbus backend) | Action buttons; sent by the daemon so they work while the GUI is closed |
| GUI | `gtk4` (feature `v4_14`), `libadwaita` (feature `v1_5`), `relm4` (+ `relm4-components`, libadwaita feature) | Message-based state fits the daemon's events; Adwaita widgets give the settings pages and setup flow |
| Tray | `ksni` | Pure-Rust StatusNotifierItem over zbus |
| CLI | `clap` 4 (derive) | |
| Errors | `thiserror` in libraries, `anyhow` in binaries | |
| Time and IDs | `jiff` or `time` (pick one: `time`, for its RFC 3339 support), `uuid` v7 | |
| Testing | `proptest`, `tempfile`, `insta`, `criterion`, `cargo-fuzz`, `tokio::test(start_paused)` | |

**Why not `google-drive3`**: it is huge generated code tied to particular hyper versions. It also gives poor control over resumable-upload chunks and stored session URIs, and it does its own retries, which would clash with ours. We only need about 12 endpoints.

### 2.4 Inside the daemon

Each account runs its own set of tasks inside the one daemon process:

```
Watcher ──raw events──> LocalEventProcessor ──dirty paths──┐
  (gds-watch)              (expected-event filter,           │
                            ignore filter, stat+db update)   ▼
RemotePoller ─changes─> RemoteChangeApplier ─dirty ids──> DirtySet ──(debounce 1–3 s)──> Planner
  (changes.list)          (upserts remote_items)                                          │ ops
                                                                                          ▼
Scanner (startup, every 6 h, after Rescan) ──────────────────────────────> DirtySet   OpQueue (SQLite)
                                                                                          │
SysMonitor (metered/battery/sleep/network) ──> PolicyGate ───────────────────────> Executor pool
                                                                       (semaphores: up 3, down 4, meta 8)
All DB writes ──> StateWriter thread (single rusqlite conn); readers use a small read-conn pool (WAL)
IPC server (zbus) reads via read conns; commands go to a Control actor via mpsc
```

- **The planner only looks at dirty items.** A full reconcile runs only after a full scan, so normal activity costs O(number of changes).
- **Supervision**: every actor runs under a supervisor loop with a CancellationToken. If an actor panics, it is logged and restarted with backoff. Hitting the watchdog timeout makes systemd restart the daemon.

### 2.5 State database (per account: `~/.local/share/gdrive-sync/<account_id>/state.db`, mode 0600)

```sql
-- meta
CREATE TABLE schema_info(k TEXT PRIMARY KEY, v TEXT);

CREATE TABLE roots(
  id INTEGER PRIMARY KEY, uuid TEXT UNIQUE NOT NULL,     -- uuid also written to <root>/.gdrive-sync/root-id
  local_path TEXT NOT NULL, remote_folder_id TEXT NOT NULL, drive_id TEXT,  -- NULL = My Drive
  mode TEXT NOT NULL CHECK(mode IN('backup','twoway','download')),
  state TEXT NOT NULL DEFAULT 'active',   -- active|paused|blocked_unmounted|blocked_remote_missing|initial_sync
  paused_until INTEGER, created_at INTEGER NOT NULL);

CREATE TABLE change_cursors(            -- one per My Drive / per shared drive in use
  drive_key TEXT PRIMARY KEY,           -- 'mydrive' or driveId
  page_token TEXT NOT NULL, updated_at INTEGER NOT NULL);

CREATE TABLE remote_items(              -- mirror of Drive metadata, keyed by Drive ID (never by path)
  file_id TEXT PRIMARY KEY, parent_id TEXT, name TEXT NOT NULL, mime_type TEXT NOT NULL,
  md5 TEXT, size INTEGER, modified_time TEXT, version INTEGER, head_revision_id TEXT,
  trashed INTEGER NOT NULL DEFAULT 0, shortcut_target_id TEXT, drive_id TEXT,
  can_edit INTEGER, can_trash INTEGER, app_props TEXT,   -- JSON (posix_mode, gds_root)
  created_time TEXT, seen_at INTEGER NOT NULL);
CREATE INDEX remote_by_parent ON remote_items(parent_id, name);

CREATE TABLE local_items(               -- last observed local stat
  root_id INTEGER NOT NULL, rel_path BLOB NOT NULL,       -- BLOB: Linux paths need not be UTF-8
  kind TEXT NOT NULL, dev INTEGER, inode INTEGER, size INTEGER, mtime_ns INTEGER, ctime_ns INTEGER,
  mode INTEGER, md5 TEXT, md5_for_mtime_ns INTEGER,       -- hash cache validity
  excluded INTEGER NOT NULL DEFAULT 0, seen_at INTEGER NOT NULL,
  PRIMARY KEY(root_id, rel_path));
CREATE INDEX local_by_inode ON local_items(dev, inode);

CREATE TABLE synced_items(              -- the BASE of the three-way merge
  root_id INTEGER NOT NULL, rel_path BLOB NOT NULL, file_id TEXT NOT NULL,
  kind TEXT NOT NULL, md5 TEXT, size INTEGER,
  local_inode INTEGER, local_mtime_ns INTEGER, remote_version INTEGER, remote_modified TEXT,
  name_on_drive TEXT NOT NULL,          -- differs from basename when disambiguated
  synced_at INTEGER NOT NULL,
  PRIMARY KEY(root_id, rel_path), UNIQUE(root_id, file_id));

CREATE TABLE ops(
  id INTEGER PRIMARY KEY, root_id INTEGER NOT NULL, kind TEXT NOT NULL,
  -- upload_new|upload_update|download|mkdir_local|mkdir_remote|move_local|move_remote|
  -- trash_local|trash_remote|conflict_split|link_stub|update_base
  rel_path BLOB, rel_path_to BLOB, file_id TEXT,
  precondition TEXT NOT NULL,           -- JSON snapshot: expected local stat / remote version
  state TEXT NOT NULL,                  -- pending|running|retry_wait|blocked|done|cancelled
  priority INTEGER NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0,
  next_attempt_at INTEGER, last_error TEXT, depends_on INTEGER, created_at INTEGER NOT NULL);
CREATE INDEX ops_ready ON ops(state, next_attempt_at, priority);

CREATE TABLE transfers(                 -- resumable sessions survive restarts
  op_id INTEGER PRIMARY KEY REFERENCES ops(id) ON DELETE CASCADE,
  direction TEXT NOT NULL, session_uri TEXT, temp_path BLOB,
  total INTEGER NOT NULL, confirmed_offset INTEGER NOT NULL DEFAULT 0,
  source_mtime_ns INTEGER, source_size INTEGER, expires_at INTEGER);

CREATE TABLE issues(                    -- conflicts + permanent errors + held mass-deletes
  id INTEGER PRIMARY KEY, root_id INTEGER, kind TEXT NOT NULL, rel_path BLOB, file_id TEXT,
  detail TEXT NOT NULL, created_at INTEGER NOT NULL, resolved_at INTEGER, resolution TEXT);

CREATE TABLE activity(
  id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, root_id INTEGER, level TEXT NOT NULL,
  action TEXT NOT NULL, rel_path BLOB, bytes INTEGER, detail TEXT);   -- pruned to 30 days / 200k rows

CREATE TABLE remote_exclusions(root_id INTEGER, file_id TEXT, PRIMARY KEY(root_id,file_id));
```

- **User settings live in a TOML file**, `~/.config/gdrive-sync/config.toml`: roots, rules and limits. You can edit it by hand, and the daemon reloads it on change.
- **SQLite holds only machine state.**

### 2.6 Sync engine

**The three-way model.** For each item the engine compares three views:
- **L**: the current local stat, plus a hash if needed.
- **R**: the current Drive metadata.
- **B**: the base, i.e. the state at the last successful sync.

Items are matched like this:
- B↔R by Drive file ID.
- B↔L by relative path, with an inode fallback for moves.

From these it works out a local change and a remote change, each one of: `None | Modified | Deleted | Moved(to) | Created`.

**Decision table (TwoWay mode):**

| Local \ Remote | None | Modified | Deleted | Moved |
|---|---|---|---|---|
| None | – | download | trash local (desktop trash) | move local |
| Modified | upload update | same md5 → just update the base; otherwise **conflict** | upload as new (local wins and the file is restored) | move local, then upload update |
| Deleted | trash remote (Drive trash) | download (the remote edit wins and the file is restored) | update the base | download at the new path |
| Moved | move remote | move remote, then download | upload as new at the new path | different targets → the remote move wins and the local copy is re-moved, with an issue logged |
| Created vs Created at the same path | | same md5 → link them; otherwise **conflict** | | |

**Backup mode:**
- Only the local column applies.
- A remote edit to a backed-up file is recorded and then overwritten by the next local change. Drive keeps the old revision.
- A file deleted on Drive is uploaded again and an activity entry is logged.
- Whether local deletions are copied to Drive is a per-root setting, `propagate_local_deletes`. It is **on by default** (files move to Drive trash, which keeps them 30 days). If it's off, deleted files stay on Drive.

**Conflicts:**
- The Drive version keeps the original name.
- The local version is renamed to `"<stem> (conflict <hostname> 2026-12-15 12-30-05)<.ext>"`, then uploaded as a new file.
- An issue is recorded and a notification is shown. Nothing is lost.

**Order of operations:**
- Remote folders are created parent first.
- Moves run before content changes.
- Deletes run deepest first.
- The `depends_on` column in `ops` records these dependencies, and the executor holds a per-path lock on parent prefixes.

**Preconditions are checked again right before running an operation:**
- Local side: the file is re-stat'ed and compared with the planned snapshot.
- Remote side: a `files.get?fields=version,md5Checksum,trashed,parents` call. Drive v3 has no If-Match on updates, so this check is the best available. The race window is milliseconds, and a lost race ends as a conflict, never as overwritten data.
- If the precondition fails, the operation is cancelled and the path is marked dirty again.

**Initial sync and new roots (union merge):**
- The first sync never deletes anything.
- Files present on both sides with the same md5 are linked.
- Files with different content become conflicts.
- Everything else is copied to the side that doesn't have it.

**Safety guards:**
- **Unmounted or missing root**: before every plan pass the engine checks `<root>/.gdrive-sync/root-id`. If the marker is missing or different, the root is set to `blocked_unmounted`. A missing root is never treated as "user deleted everything". The same applies if the remote root folder is trashed or missing.
- **Mass-delete guard**: if a single plan pass would delete more than 50 items, or more than 10% of a root (both configurable), the deletes are held as an issue and the GUI asks the user to confirm.

**Move detection:**
- **Local**:
  - Inside the watched tree, inotify's `MOVED_FROM`/`MOVED_TO` pair is joined by the debouncer.
  - Moves into or out of the tree, or across a watch overflow, are caught by holding unpaired deletes for 3 s and matching them against creates by `(dev, inode)` and size/mtime in `local_items`.
  - If that fails too, a new file is matched to a just-deleted one by md5 and size, which becomes a remote move instead of a re-upload.
- **Remote**: the change feed reports a changed `parents` or `name` for a known ID. Drive now allows only one parent per file, so the remote side is a proper tree.

**Hashing:**
- Local files count as changed only if `(size, mtime_ns, ctime_ns, inode)` changed. Only then is the md5 recomputed, in a blocking pool of 2 threads at low priority.
- On upload the md5 is computed while streaming and checked against the `md5Checksum` Drive returns.
- A file is uploaded only once it has been stable for the debounce window (2 s).
- If the file changes during upload (re-stat afterwards), the upload is redone and no base row is written.

**Atomic writes and preventing sync loops:**
- Downloads go to `<root>/.gdrive-sync/tmp/<uuid>.gdsync-tmp`, on the same filesystem. The app always ignores this folder.
- After download: fsync, set mode and mtime, record an **ExpectedEvent** `{path, size, mtime_ns}` with a 10 s lifetime, then `renameat2` (NOREPLACE when the target should not exist, otherwise a plain rename after checking the local precondition again).
- **Echoes of the app's own local writes**: the event processor drops a watcher event if a fresh stat of the path matches an ExpectedEvent, then updates `local_items` and the base.
- **Echoes of the app's own Drive writes**: when the change feed shows a file whose `(version, md5)` matches the base just written, nothing is done.

**Retries and rate limits:**

| Error | Handling |
|---|---|
| Network errors, 5xx, 429, 403 with `rateLimitExceeded` / `userRateLimitExceeded` | Transient. Back off from 1 s doubling to a 15 min cap, with full jitter. A rate-limit error also halves the account's governor rate for 5 minutes, then it climbs back slowly. |
| 401 | Refresh the token once and retry. If that fails, the account needs sign-in again (notification). |
| 403 `storageQuotaExceeded` / `uploadLimitExceeded` (750 GB/day) | The account pauses uploads until the next day or until quota frees up. |
| 404, 403 `insufficientFilePermissions`, invalid name | Permanent. The operation is blocked and an issue is raised. |
| Anything after 10 attempts | Blocked and shown in the GUI's Issues list. |

The default governor rate is 8 requests/s per account with a burst of 20. That stays well under Drive's default per-user quota.

**Remote polling:**
- `changes.list` with `pageToken`, `includeRemoved=true`, `supportsAllDrives=true`, `includeItemsFromAllDrives=true`, `spaces=drive`, and a minimal `fields` list.
- Interval:
  - 15 s while there has been activity in the last 5 minutes.
  - 60 s when idle.
  - 5 min on battery or a metered network.
  - An immediate poll after resume from sleep, network up, or "Sync now".
- **Initial listing** (and changes scoped to shared drives):
  1. Fetch `changes.getStartPageToken` first.
  2. Then list the tree breadth-first, OR-ing up to 50 parents per `files.list` query with `pageSize=1000`.
  3. Then apply the changes that arrived since the token.

### 2.7 The watcher and inotify limits

- **No recursive watches.** The watcher walks the tree with `ignore::WalkBuilder` and adds one non-recursive inotify watch per directory that is not excluded. This is the key to scaling: `node_modules` and friends never use up watches.
- On a directory-create event, the new directory is walked and watched before its contents are processed. This closes the race where files are created just as the directory appears.
- **Watch budget**:
  - Read `/proc/sys/fs/inotify/max_user_watches` (274,998 on your machine).
  - Use at most 80% of it, because other apps such as IDEs share the limit.
  - Count the directories during setup and in the GUI's folder summary.
- **Running out**:
  - Adding a watch fails with ENOSPC, which notify reports as a max-watches error.
  - The root's remaining unwatched subtrees switch to **poll mode**: a scan every 5 min, comparing stats only.
  - The GUI shows a banner with a one-click fix, which runs `pkexec` to write `/etc/sysctl.d/60-gdrive-sync-inotify.conf` (`fs.inotify.max_user_watches=1048576`) and apply it with `sysctl --system`.
  - Each watch costs about 1 KiB of kernel memory. The banner states that cost.
- **Queue overflow** (`IN_Q_OVERFLOW`): notify sets a `Rescan` flag, which triggers a full stat-only rescan of that root. Content is hashed again only where the stat changed.
- **Safety-net rescan**: every 6 h, and at daemon start.
- **fanotify is not an option**: watching a whole filesystem with fanotify needs CAP_SYS_ADMIN, which a per-user daemon doesn't have.

---

## 3. Google Drive integration

### 3.1 Endpoints used (Drive API v3)

- `about.get` (user, storageQuota, maxUploadSize)
- `files.list`, `files.get` (metadata, and `alt=media` with `Range` for resumable downloads; `acknowledgeAbuse=true` when the user chooses to)
- `files.create` (folders, small files under 5 MiB with `uploadType=multipart`, and `uploadType=resumable` for larger files)
- `files.update` (content, name, `addParents`/`removeParents`, `trashed=true`, `modifiedTime`, `appProperties`)
- `files.export` (Google Docs; limited to 10 MB of exported content, so `exportLinks` is used for larger ones)
- `changes.getStartPageToken`, `changes.list`
- `drives.list` (shared drives)
- `revisions.list` / `revisions.update` (keepForever), in v1
- Never `files.delete`. Deletes always go through trash.

All calls pass `supportsAllDrives=true` and a minimal `fields` mask.

### 3.2 Resumable transfers

**Uploads:**
- Chunks are 16 MiB by default and must be a multiple of 256 KiB. They shrink to 1 MiB on slow links.
- The session URI is saved in `transfers` before the first byte is sent. Sessions last about a week.
- **On restart**: send `PUT` with `Content-Range: bytes */<total>` to ask how much arrived. A `308` reply carries a `Range` header with the confirmed offset, and the upload continues from there. A `404`/`410` means the session is gone, so the upload starts again.
- The md5 is rebuilt on resume by reading the file up to the confirmed offset.
- Local `mtime` is sent as `modifiedTime` so timestamps round-trip.

**Downloads:**
- Streamed into the temp file. On restart, a `Range: bytes=<len>-` request continues it.
- The finished file is checked against `md5Checksum` before the atomic rename.

**Bandwidth throttling**: one shared byte-rate limiter per direction (`governor`) wraps the upload body stream (`reqwest::Body::wrap_stream`) and the download stream.

### 3.3 OAuth, scopes and the client ID (decision)

**Flow:**
1. The daemon starts an `axum` listener on `127.0.0.1:<random>`.
2. It builds the authorization URL with PKCE (S256), a random `state`, `access_type=offline` and `prompt=consent`.
3. The GUI opens that URL through the portal's OpenURI (`ashpd`).
4. The callback checks `state`, exchanges the code (Desktop clients send their non-secret `client_secret` in this exchange) and stores the refresh token in the Secret Service.
5. The listener shuts down after one use or after 5 minutes.

Access tokens stay in memory only. They are refreshed 5 minutes before they expire, and an `RwLock` makes sure only one refresh runs at a time.

**Scope choice:**

| Scope | What it allows | Verification cost |
|---|---|---|
| `drive.file` | Only files this app created or the user explicitly opened with it. Backup mode works. Two-way sync of existing Drive folders does not: files added through the web UI are invisible to the app. | Non-sensitive. Light review, no security assessment. |
| `drive` (full) | Everything, including two-way sync, shared drives and selective sync of existing content. | **Restricted.** A public app needs verification and a yearly third-party security assessment (CASA), at real cost and time. |

**Recommendation for v1: you bring your own client ID and use `drive`.**
- The setup screen walks the user through it, with a step-by-step guide in `docs/BYO_CLIENT_ID.md`:
  1. Create a Google Cloud project.
  2. Enable the Drive API.
  3. Set up the consent screen as External, with the `drive` scope.
  4. Create a **Desktop app** OAuth client.
  5. **Set the publishing status to "In production" without submitting for verification.**
- **Why step 5 matters**:
  - If the app stays in "Testing", Google expires refresh tokens after about 7 days. The user would have to sign in again every week, and the app is capped at 100 test users.
  - An unverified production app shows an "unverified app" warning that the user clicks through. It works for up to 100 users, which is fine for personal use.
- The setup screen says all of this plainly. A refresh that fails with `invalid_grant` raises a clear "Sign in again" notification.
- **Later, for public distribution**: ship a bundled, verified client that uses `drive.file` for a "Backup-only (easy setup)" path, plus BYO `drive` for two-way sync. A bundled `drive` client is only worth it if you decide to pay for CASA.

### 3.4 Google-native files

- Google Docs, Sheets and Slides (`application/vnd.google-apps.*`) and shortcuts have **no `md5Checksum` and no `size`**. They are never handled as normal files.
- **Default in v1: link files.** For each one, write `Name.gdoc.desktop` (`Type=Link`, `URL=webViewLink`), mark it read-only and record it as `kind=link_stub`. Changes to it are ignored.
- **Optional per root: export snapshots.** Export one-way to `.odt`/`.ods`/`.odp` or `.docx`/`.xlsx`/`.pptx`, triggered by `version` changes and marked read-only. The 10 MB export limit applies. Exports are **never uploaded back**.
- Shortcuts to files become link files. Shortcuts to folders are skipped and logged.

### 3.5 Drive is not a POSIX filesystem

- **IDs, not paths**: everything on the remote side is keyed by file ID.
- **Duplicate names in one folder**:
  - The item with the oldest `createdTime` gets the plain name.
  - The others get `"<stem> [<first 6 chars of id>]<.ext>"` locally.
  - `name_on_drive` keeps the real name, so a local rename maps back correctly.
- **Names**:
  - Drive allows `/` in names; locally it becomes `∕` (U+2215) and is mapped back.
  - Local names that are not valid UTF-8 can't be uploaded. They are skipped and an issue is raised.
  - `.` and `..` are rejected, and very long names are skipped.
- **Case**: Linux and Drive are both case-sensitive, so nothing needs mapping. A note covers syncing to case-insensitive mounted filesystems (FAT/exFAT): flag the collision and skip.
- **File types and links**:
  - Special files (fifo, socket, device) are skipped.
  - Hard links are treated as separate files.
  - Symlinks are never followed (this avoids loops). They are skipped and logged by default.
- **Permissions**: the executable bit (the `mode & 0o111` bits) goes in `appProperties.posix_mode`. Each property is limited to 124 bytes and at most 30 per app, which is plenty. It is restored on download. Extended attributes come later.

---

## 4. GUI and tray

### 4.1 Toolkit decision: gtk4-rs + libadwaita + relm4

| Option | Verdict |
|---|---|
| **gtk4 + libadwaita** | **Chosen.** The most mature Linux toolkit with Rust bindings: accessibility through AT-SPI, native file chooser via portal, HiDPI, Wayland and X11, and the Adwaita settings-page and setup widgets this app needs. GTK4 is already installed on Ubuntu, Debian, Pop and Mint. Cost: build-time C dependencies; it looks GNOME-like on KDE and XFCE. |
| iced / libcosmic | Looks native on **COSMIC, your own desktop**, and is pure Rust. But accessibility is weak, there are fewer ready-made widgets (tree views, settings forms), and libcosmic is designed for COSMIC and looks out of place on GNOME, KDE and XFCE. Revisit if COSMIC becomes the only target. |
| Slint | Good, but its desktop-integration and accessibility story is thinner, and its licensing has terms to read for GPL or commercial use. |
| egui | Immediate-mode drawing that doesn't look native and has weak accessibility. Wrong fit for a settings-heavy desktop app. |
| Tauri | Brings a WebKitGTK webview and a JS frontend. Heavy for a tray app, with two languages to maintain. |

**Your own desktop**: on COSMIC, libadwaita apps get COSMIC's accent and dark-mode colours through its GTK theme sync. The app will look **slightly GNOME-styled** there. That is an accepted cost.

**Minimum supported systems**: Ubuntu 24.04 (GTK 4.14, libadwaita 1.5) and Debian 13. Pop!_OS 26.04 meets this.

**Build dependencies**:
- `build-essential pkg-config libgtk-4-dev libadwaita-1-dev`
- No OpenSSL, libdbus or libsqlite dev packages are needed (rustls, zbus and bundled SQLite).

### 4.2 Screens

The main window uses `AdwNavigationSplitView` with these pages:
1. **Overview**: overall status, current transfers with progress, a quota bar and a Pause button.
2. **Folders**: a list of roots, each showing mode, status, item count and size. Each root has a detail page with:
   - local and Drive location
   - mode
   - ignore rules: an editor with a preview of what is excluded and a counter of watches used
   - deletion policy
   - Google Docs policy
   - selective-sync tree
   - Remove ("Stop syncing", with an option to keep or trash the Drive copy)
3. **Activity**: a virtualised list, with filter and search.
4. **Issues**: conflicts (keep local / keep Drive / keep both), blocked operations, held mass-deletes and watch-limit warnings.
5. **Settings**:
   - Accounts (add/remove, sign in again)
   - Network: bandwidth limits; pause on metered (default **on**)
   - Power: lower activity on battery (default on); pause below a set battery % (default off)
   - Startup
   - Advanced: inotify budget, log level, open log folder, rescan now

**First-run setup** (`AdwCarousel` / navigation pages):
1. Welcome
2. OAuth client (paste the client ID and secret, or import the downloaded JSON, with the guide link)
3. Sign in
4. Choose folders, with Documents, Pictures and Desktop suggested from the XDG user directories
5. Mode and Drive destination for each folder
6. Exclusion presets
7. Summary: total size compared with free quota, file count, watch count
8. Finish: enables the systemd user unit and autostart

### 4.3 Tray

**What it shows**:
- `ksni` StatusNotifierItem with symbolic icons for idle, syncing, paused, error and offline.
- Tooltip: "Up to date" or "Uploading 12 files (340 MB)".
- Menu:
  - Status line
  - Open the folder for each root
  - Open the Drive web UI
  - Pause ▸ 1 h / 8 h / Until resumed; Resume
  - Sync now
  - Show window
  - Quit (closes the GUI only)
  - Quit and stop syncing

**Support on each desktop**:

| Desktop | Tray support |
|---|---|
| KDE, XFCE (`xfce4-statusnotifier-plugin` / panel SNI support), Cinnamon | Native |
| Ubuntu GNOME | Works through `gnome-shell-extension-appindicator`, which Ubuntu ships enabled |
| Debian GNOME | Needs the AppIndicator extension. The package `Recommends` it. |
| **COSMIC** | Its status-area applet supports SNI. **Check on your machine in M4.** |

**When there is no tray**:
- Detected by the absence of `org.kde.StatusNotifierWatcher` on the bus.
- The GUI then doesn't hide-to-tray. `--background` starts nothing visible, and the daemon keeps syncing and sending notifications.
- It also asks the Background portal (`ashpd`) so GNOME lists it under Background Apps.

### 4.4 File-manager status icons (later; each needs checking)

The daemon exposes `GetFileStatus(paths) -> a(sy)` and a `FileStatusChanged(as)` signal for any file-manager plugin.

| File manager | Plan | Status |
|---|---|---|
| Dolphin | `KOverlayIconPlugin`, a KF6 C++ plugin | API exists. Best target. |
| Nemo / Caja | `nemo-python` / `caja-python` emblems | API exists |
| Nautilus | `nautilus-python` gives menu items. Nautilus 4x removed emblems or shows them only in a limited way. | **Check.** Fall back to menu items only. |
| COSMIC Files | No extension API that I know of | **Check.** Likely not possible. |

Context menu actions: "View on Drive", "Copy share link", "Version history", "Exclude from sync".

---

## 5. Packaging and distribution

**The package**: one binary package, `gdrive-sync`, built by `cargo-deb`. Its metadata lives in `crates/gdrive-sync/Cargo.toml` under `[package.metadata.deb]`, which lists all three binaries as assets.

**Installed files**:
- `/usr/bin/{gdrive-syncd,gdrive-sync,gdrive-sync-ctl}`
- `/usr/lib/systemd/user/gdrive-syncd.service`
- `/usr/share/dbus-1/services/io.github.OWNER.GdriveSync1.service`
- `/usr/share/applications/…desktop`, `/usr/share/metainfo/…metainfo.xml`, `/usr/share/icons/hicolor/...`
- `/usr/share/gdrive-sync/autostart.desktop` (template)

**Package fields**:
- `Depends: $auto`, which resolves to libgtk-4-1, libadwaita-1-0 and libc6.
- `Recommends: xdg-desktop-portal, gnome-keyring | kwalletmanager | keepassxc, gnome-shell-extension-appindicator`.

**systemd user unit**:
- `Type=notify`, `WatchdogSec=60`, `Restart=on-failure`, `RestartSec=5`
- `Nice=10`, `IOSchedulingClass=idle`, `CPUWeight=50`
- `NoNewPrivileges=yes`, `LockPersonality=yes`, `RestrictRealtime=yes`, `MemoryDenyWriteExecute=yes`, `SystemCallArchitectures=native`
- `WantedBy=default.target`
- Each user enables it from the GUI when they finish setup. The package postinst does **not** enable it for all users globally.

**Maintainer scripts**:
- `postinst`: refreshes caches (`update-desktop-database`, `gtk-update-icon-cache`) only. Nothing else.
- `prerm`: nothing user-scoped.
- `postrm purge`: never touches home directories. The README documents `gdrive-sync-ctl reset` for removing local data.

**Versioning and releases**:
- SemVer, git tag `vX.Y.Z`, Debian version `X.Y.Z-1`.
- `release-plz` manages the changelog and tags.

**CI (GitHub Actions)**:
- **Every push and PR**: `fmt --check`, `clippy -D warnings`, `cargo test` on `ubuntu-24.04` with the build dependencies installed, `cargo deny check`, and a fuzz smoke run (60 s).
- **On a tag**: build debs for amd64 (`ubuntu-24.04`) and arm64 (`ubuntu-24.04-arm`).
  - Building on the oldest supported release keeps the glibc requirement low.
  - Check with `lintian`, then smoke-test an install in `debian:13` and `ubuntu:24.04` containers.
  - Publish a GitHub Release with SHA256SUMS and signatures.
- **Nightly**: tests against the real Drive API with a dedicated test account (refresh token stored as a CI secret), plus a 1-hour soak test.

**apt repository**:
- Built with `aptly`, signed with a dedicated GPG key and hosted on GitHub Pages or object storage.
- Users add a deb822 file at `/etc/apt/sources.list.d/gdrive-sync.sources` with `Signed-By: /usr/share/keyrings/gdrive-sync.gpg`.
- Updates arrive through apt or the Software Updater. **No self-updater** inside the deb. The GUI only has an opt-in "new version available" check.

**Other formats**:
- **Flatpak**: later. It needs the Background portal instead of systemd, plus `--filesystem` permissions for the chosen folders.
- **AppImage**: skipped. It fits a system daemon, D-Bus activation and user units badly.
- **Official Debian packaging** (dh-cargo with vendored crates): later, only if you aim for the Debian archive.

---

## 6. Security and privacy

- **Tokens**: the refresh token lives only in the Secret Service, under the attributes `{service: io.github.OWNER.GdriveSync, account: <email>}`. The access token is kept in memory only, wrapped in `secrecy::SecretString`.
  - If no Secret Service is present, the app refuses to store tokens and explains how to install gnome-keyring or KeePassXC. It never writes plaintext tokens to disk.
  - If the keyring is locked at login (for example with autologin), the daemon waits and asks for an unlock through the Secret Service.
- **The client secret** for a bring-your-own Desktop client isn't really secret. It is still stored in the keyring rather than in config.toml.
- **OAuth flow**: PKCE S256, the `state` parameter is checked, the listener binds only to 127.0.0.1, it handles one callback and times out.
- **Logs**: secret types can't be printed through `Debug`. A redaction step strips `Authorization` headers, `access_token`/`refresh_token`/`code` query and JSON fields, and upload session URIs (which carry an upload ID that grants access). File paths are logged at debug level only; info level logs root-relative paths.
  - Log files are mode 0600 and kept for 7 days.
- **File permissions**: config, data and state directories are 0700; database and log files 0600.
- **Least privilege**:
  - The daemon runs as the user and never as root.
  - The only privileged action is the optional inotify sysctl change, done through `pkexec` with one fixed command line.
  - It only touches the configured roots and its own XDG directories.
- **TLS**: rustls with the system's trusted certificates. No option to turn off certificate checks.
- **Supply chain**: `cargo-deny` (advisories, licences, duplicate crates), `Cargo.lock` committed, minimal crate features, and dependency updates by Dependabot or Renovate.
- **Client-side encryption (stretch, Backup mode only)**:
  - File contents are encrypted with the `age` format (streaming XChaCha20-Poly1305).
  - File names are encrypted deterministically (AES-SIV).
  - The key is kept in the keyring, plus a recovery passphrase the user exports.
  - Encrypted roots can't be read in the Drive web UI. They have their own restore flow.

---

## 7. Testing

1. **Unit tests**:
   - ignore-rule layering
   - name sanitising and duplicate-name handling
   - the decision table (one test per cell)
   - backoff and error classification
   - resumable-upload state machine (308/404/410)
   - change-feed decoding
   - database migrations (snapshots with `insta`)
2. **Property tests (proptest) on the engine**, run against `MemFs` (an in-memory `LocalFs`) and `FakeDrive` (an in-memory `DriveApi`) on a deterministic, paused tokio clock with a seeded order of events. The generators produce random sequences of local operations (create/write/rename/delete/mkdir/rmdir, editor-style save-to-temp-then-rename) and remote operations (the same, plus duplicate names, trash/untrash and moves into excluded folders), interleaved with partial sync runs and injected failures. The invariants:
   - **Convergence**: after things settle, in TwoWay mode the local tree equals the remote tree (ignoring excluded items and link files).
   - **No data loss**: every file content that existed at a sync point is still present locally, on Drive, in a trash, or in a conflict copy.
   - **Idempotency**: once converged, planning again produces no operations.
   - **Termination**: the number of operations is bounded, so there are no sync loops.
   - **Safety**: a missing root or a mass delete never produces remote trash operations without confirmation.
3. **A fake Drive server for integration tests**: an in-process `axum` server in `gds-testkit` that implements the endpoint subset from §3.1, including resumable uploads, `Range` downloads, the change feed with page tokens, and export.
   - It can inject faults: 429s, rate-limit 403s, 5xx, dropped connections mid-chunk, slow responses, and expired sessions.
   - The real `HttpDrive` client and the full daemon run against it.
4. **Contract tests against the real API**: nightly, on a test account. They check that the fake server behaves like Drive (field shapes, 308 semantics, change-feed ordering).
5. **Filesystem fuzzing**: an end-to-end harness that runs the daemon on a real temp directory (ext4 and tmpfs) and replays random operation scripts at high rates, including `git checkout` storms, `rsync` into the tree, `unzip` of 50k files, and vim/LibreOffice/VS Code save patterns. It then checks convergence against the fake server. `cargo-fuzz` targets cover the ignore parser, the name codec and the change-feed parser.
6. **Soak and performance tests**:
   - A 72 h run on a synthetic tree of 1M files and 100k directories with a steady trickle of edits.
   - Track RSS memory, open file descriptors, watch count, database size, operation latency, and any operations stuck after 2 h (must be zero).
   - `criterion` benchmarks for scanning, hashing and planning.
7. **GUI tests**: a test of the D-Bus interface contract (a GUI view-model run against a mock daemon that implements the same zbus interface), plus a manual checklist for each desktop: GNOME, KDE, XFCE and **COSMIC**.

---

## 8. Key data models and traits (sketch)

```rust
// gds-core
pub enum SyncMode { Backup, TwoWay, DownloadOnly }
pub enum DeletePolicy { Propagate /* to Drive trash */, KeepRemote }
pub enum NativeDocPolicy { Skip, LinkStub, Export { format: ExportFormat } }
pub struct RootConfig {
    pub uuid: Uuid, pub local_path: PathBuf, pub remote_folder_id: DriveId, pub drive_id: Option<SharedDriveId>,
    pub mode: SyncMode, pub delete_policy: DeletePolicy, pub native_docs: NativeDocPolicy,
    pub ignore: IgnoreConfig, pub max_file_size: Option<u64>, pub follow_gitignore: bool,
}
pub struct LocalMeta { pub kind: EntryKind, pub dev: u64, pub inode: u64, pub size: u64,
                       pub mtime_ns: i128, pub ctime_ns: i128, pub mode: u32, pub md5: Option<Md5> }
pub struct RemoteMeta { pub id: DriveId, pub parent: Option<DriveId>, pub name: String, pub mime: String,
                        pub md5: Option<Md5>, pub size: Option<u64>, pub modified: OffsetDateTime,
                        pub version: i64, pub trashed: bool, pub app_props: AppProps }
pub struct BaseEntry { pub rel_path: RelPath, pub file_id: DriveId, pub kind: EntryKind, pub md5: Option<Md5>,
                       pub local_inode: u64, pub local_mtime_ns: i128, pub remote_version: i64, pub name_on_drive: String }

// gds-drive
#[async_trait] pub trait DriveApi: Send + Sync {
    async fn about(&self) -> Result<About>;
    async fn get(&self, id: &DriveId, fields: Fields) -> Result<RemoteMeta>;
    async fn list_children(&self, parents: &[DriveId], page: Option<String>) -> Result<Page<RemoteMeta>>;
    async fn changes(&self, cursor: &ChangeCursor) -> Result<ChangesPage>;
    async fn start_page_token(&self, drive: Option<&SharedDriveId>) -> Result<String>;
    async fn create_folder(&self, parent: &DriveId, name: &str) -> Result<RemoteMeta>;
    async fn upload(&self, req: UploadRequest, src: Box<dyn UploadSource>, sess: &mut dyn SessionStore) -> Result<RemoteMeta>;
    async fn download(&self, id: &DriveId, dst: &mut dyn DownloadSink, from: u64) -> Result<()>;
    async fn export(&self, id: &DriveId, mime: &str, dst: &mut dyn DownloadSink) -> Result<()>;
    async fn update_meta(&self, id: &DriveId, patch: MetaPatch) -> Result<RemoteMeta>; // rename/move/trash/props
}
pub trait TokenStore: Send + Sync { /* get/put/delete refresh token via keyring */ }

// gds-engine
pub trait LocalFs: Send + Sync { /* stat, read_stream, write_temp, rename_noreplace, trash, set_times, mkdir */ }
pub trait Clock: Send + Sync { fn now(&self) -> Instant; }
pub enum Op { UploadNew{..}, UploadUpdate{..}, Download{..}, MkdirLocal{..}, MkdirRemote{..},
              MoveLocal{..}, MoveRemote{..}, TrashLocal{..}, TrashRemote{..}, ConflictSplit{..},
              LinkStub{..}, UpdateBase{..} }
pub fn reconcile(local: Option<&LocalMeta>, remote: Option<&RemoteMeta>, base: Option<&BaseEntry>,
                 mode: SyncMode, policy: &Policies) -> Decision;   // pure function: property-test target
```

**D-Bus interface `io.github.OWNER.GdriveSync1.Daemon`**:
- **Methods**:
  - `GetStatus() -> a{sv}`
  - `ListAccounts()`, `BeginSignIn(s client_json) -> s auth_url`, `SignOut(s account)`
  - `ListRoots(s account)`, `AddRoot(s account, RootDto)`, `UpdateRoot(RootDto)`, `RemoveRoot(s uuid, b trash_remote)`
  - `ListRemoteFolders(s account, s parent_id)`
  - `Pause(s root_or_all, u seconds)`, `Resume(s)`, `SyncNow(s)`
  - `ListActivity(t before_id, u limit)`, `ListIssues()`, `ResolveIssue(t id, s choice)`
  - `GetQuota(s account)`, `PreviewIgnore(RootDto) -> (u excluded_count, as sample)`
  - `GetFileStatus(as paths)`
- **Signals**:
  - `StatusChanged`, `ActivityAppended`, `IssueRaised`, `SignInFinished(s account, b ok, s error)`, `FileStatusChanged`
  - `TransferProgress`, sent at most 4 times a second
- Data structures derive `zvariant::Type` and serde. The interface name carries the version number "1".

---

## 9. Roadmap (one experienced Rust developer; rough estimates)

| Milestone | Tasks, in order | Effort |
|---|---|---|
| **M0 Foundations** | Workspace and lints; CI; `gds-core` config and XDG paths; tracing with redaction; zbus interface skeleton (daemon and GUI ping each other); systemd unit with D-Bus activation; cargo-deb producing an installable stub deb | 1–1.5 wk |
| **M1 Auth and Drive client** | OAuth PKCE loopback; keyring token store; `HttpDrive`: about/list/get/create/update/changes; resumable upload and range download with stored sessions; governor rate limiting and backon retries; `gds-testkit` FakeDrive and axum fake server | 2–2.5 wk |
| **M2 Local side** | Ignore engine (layered, `.gdriveignore`); parallel scanner; watcher manager (per-directory watches, budget, ENOSPC fallback to polling, rescan on overflow); expected-event filter; `gds-state` schema, migrations and writer thread | 2 wk |
| **M3 Backup engine (MVP core)** | Planner for the local column; op queue and executor with semaphores and precondition checks; md5 cache; upload pipeline; Drive-trash deletes; missing-root and mass-delete guards; initial union sync; activity and issues tables | 2.5–3 wk |
| **M4 GUI MVP** | relm4 app shell; setup flow; folder pages and rule editor; Overview, Activity and Issues pages; ksni tray (**test on COSMIC, GNOME, KDE and XFCE**); notifications; autostart and unit enabling; quota display | 2.5–3 wk |
| **→ 0.1 MVP release** | Backup-only, single account | **about 11–13 weeks** |
| **M5 Two-way sync** | Change-feed poller with adaptive intervals; remote tree mirror; full three-way reconcile; move detection on both sides; conflicts; download pipeline with atomic writes; selective sync; Google Docs link files and export; duplicate-name handling; proptest suite | 4–5 wk |
| **M6 v1 hardening** | Bandwidth limits; metered, battery and sleep awareness; multiple accounts; shared drives; CLI; storing the executable bit; fuzz and soak harnesses; apt repository and signed releases; docs | 3–4 wk |
| **→ 1.0 release** | | **about 22–26 weeks total** |
| **M7 Later** | File-manager plugins (Dolphin, then Nemo, then Nautilus menus) 2–4 wk; client-side encryption about 4 wk; Flatpak about 2 wk; translations about 1 wk; FUSE on-demand files (`fuser`, separate mount, cache eviction) 8–12 wk | |

### Risks and mitigations

| Risk | Mitigation |
|---|---|
| Running out of inotify watches (274,998 on your machine; huge trees) | Never watch excluded directories; budget at 80%; switch to polling per subtree on ENOSPC; one-click sysctl fix in the GUI; rescan on overflow |
| Rename detection gaps (moves across the watch boundary, overflow) | Hold unpaired deletes for 3 s and match by inode, then by md5 and size; worst case is a re-upload, never data loss |
| Duplicate names and the non-POSIX Drive tree | Key everything on Drive IDs; predictable local suffixes; `name_on_drive` column; property tests generate duplicates |
| Google Docs have no md5 or size | Never handled as normal files: link files or one-way exports, never uploaded back |
| Rate limits and the 750 GB/day upload cap | Per-account governor, AIMD rate halving, backoff with jitter; quota errors pause uploads with a notification |
| OAuth verification and CASA; 7-day token expiry in Testing | v1 bring-your-own client set to "In production" unverified; clear setup guide; `invalid_grant` leads to a sign-in prompt; later a `drive.file` bundled client |
| Mass deletes from an unmounted disk or a user mistake | Root marker file; delete thresholds; trash-only deletes on both sides |
| Sync loops from the app's own writes | ExpectedEvent filter; base comparison on change-feed echoes; termination property test |
| Editors saving through temp file and rename | Debounce plus inode-based base matching; default ignores for editor temp files |
| Tray missing on stock GNOME; COSMIC SNI behaviour | Detect `StatusNotifierWatcher`; Recommends the appindicator extension; Background portal fallback; manual COSMIC check in M4 |
| Nautilus and COSMIC Files may have no emblem API | Status icons are a later, per-file-manager item; ship Dolphin and Nemo first |
| Keyring missing or locked (XFCE, headless) | Refuse plaintext tokens; guided install; wait for unlock |
| Drive API changes | Thin client and contract tests; nightly runs against the real API |

### Open questions

1. **Main desktop**: is COSMIC the main target (it is your own), with GNOME, KDE and XFCE as secondary? If COSMIC matters most, would you accept a GNOME-styled look there, or should we revisit libcosmic/iced? **Recommendation: keep GTK4.**
2. **Client ID**: is bring-your-own OK for v1 (personal use, up to 100 users, one-time "unverified app" warning)? Or do you plan public distribution, which would mean a bundled client and a security-assessment budget? **Recommendation: bring-your-own now; a `drive.file` bundled client later.**
3. **Google Docs default**: link files (my recommendation), skip, or export snapshots, and if exporting, ODF or OOXML?
4. **Backup-mode deletions**: copy local deletes to Drive trash (the proposed default) or keep deleted files on Drive forever?
5. **Final app name and app ID**: `io.github.OWNER.GdriveSync` is a placeholder, and "Google" can't be a prominent part of the name.
6. **Architectures**: amd64 only, or arm64 too, from 1.0?

### Critical Files for Implementation

All of these are planned paths; the project folder is still empty.
- `crates/gds-engine/src/reconcile.rs`: the three-way decision function and planner, the main target of the property tests.
- `crates/gds-drive/src/client.rs`: the Drive v3 client, resumable transfers, the change feed, rate limiting and retries.
- `crates/gds-state/migrations/0001_init.sql`: the state schema from §2.5.
- `crates/gds-watch/src/manager.rs`: per-directory watches, the watch budget, the ENOSPC and overflow fallbacks, and the expected-event filter.
- `data/systemd/gdrive-syncd.service`: the user unit, together with the cargo-deb metadata in `crates/gdrive-sync/Cargo.toml`.