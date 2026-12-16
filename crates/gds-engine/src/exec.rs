//! One sync pass over one folder: observe, plan, apply.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use gds_core::PRIVATE_DIR;
use gds_core::config::{Config, RootConfig, SyncMode};
use gds_core::ignore_rules::IgnoreRules;
use gds_drive::{DriveApi, DriveError, ErrorKind, MetaPatch, RemoteFile, Target};

use crate::db::Db;
use crate::plan::{self, Action, Base, Local, Options, under};
use crate::remote::{self, Mirror, NativeDoc};
use crate::scan;

const PARALLEL_TRANSFERS: usize = 4;

/// Where locally deleted files go.
pub enum Trash {
    Desktop,
    /// Used by tests.
    Directory(PathBuf),
}

impl Trash {
    fn put(&self, path: &Path) -> Result<()> {
        match self {
            Trash::Desktop => trash::delete(path).context("cannot move to trash"),
            Trash::Directory(dir) => {
                std::fs::create_dir_all(dir)?;
                let name = format!("{}-{}", uuid::Uuid::new_v4(), path.file_name().unwrap_or_default().to_string_lossy());
                std::fs::rename(path, dir.join(name))?;
                Ok(())
            }
        }
    }
}

pub type Active = Arc<Mutex<BTreeSet<String>>>;

#[derive(Debug, Default)]
pub struct PassReport {
    pub changed: usize,
    /// Work is waiting for files to settle: run again soon.
    pub again: bool,
    /// Deletions are held until the user confirms.
    pub held_deletes: usize,
    pub files: usize,
    pub bytes: u64,
}

pub struct Engine {
    pub db: Arc<Db>,
    pub drive: Arc<dyn DriveApi>,
    pub trash: Trash,
    /// Files modified more recently than this are left for the next pass.
    pub settle: Duration,
    /// Set to abandon the running pass between two actions.
    pub stop: Arc<AtomicBool>,
    /// Paths being worked on, for progress display.
    pub active: Active,
}

fn marker(root: &RootConfig) -> PathBuf {
    root.local_path.join(PRIVATE_DIR).join("root-id")
}

/// Creates the marker that proves later on that the folder is really there.
fn prepare_root(db: &Db, root: &RootConfig) -> Result<()> {
    let marker = marker(root);
    let known = db.get(&format!("marker:{}", root.id))?.is_some();
    if std::fs::read_to_string(&marker).is_ok_and(|s| s.trim() == root.id) {
        db.set(&format!("marker:{}", root.id), "1")?;
        return Ok(());
    }
    if known {
        bail!("{} is missing or not the folder that was synced (unmounted disk?)", root.local_path.display());
    }
    if !root.local_path.is_dir() {
        bail!("{} does not exist", root.local_path.display());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(marker.parent().unwrap())?;
    std::fs::write(&marker, &root.id)?;
    db.set(&format!("marker:{}", root.id), "1")?;
    Ok(())
}

fn stat(path: &Path) -> Option<Local> {
    let m = std::fs::symlink_metadata(path).ok()?;
    Some(Local {
        is_dir: m.is_dir(),
        size: if m.is_dir() { 0 } else { m.len() },
        mtime_ns: m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec()),
        inode: m.ino(),
        md5: None,
    })
}

/// True while the file still is what the scan saw (or is still absent).
fn unchanged(path: &Path, seen: Option<&Local>) -> bool {
    match (stat(path), seen) {
        (None, None) => true,
        (Some(now), Some(then)) => {
            now.is_dir == then.is_dir && (now.is_dir || (now.size == then.size && now.mtime_ns == then.mtime_ns))
        }
        _ => false,
    }
}

/// Refuses to write through a symlink that would lead outside the folder.
fn safe_path(root: &Path, rel: &str) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        if matches!(*part, "" | "." | "..") {
            bail!("unsafe path {rel}");
        }
        path.push(part);
        if i + 1 < parts.len() && path.is_symlink() {
            bail!("{rel} goes through a symbolic link");
        }
    }
    Ok(path)
}

fn split(rel: &str) -> (&str, &str) {
    rel.rsplit_once('/').unwrap_or(("", rel))
}

fn conflict_name(rel: &str) -> String {
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let host = if host.trim().is_empty() { "this computer".into() } else { host.trim().to_string() };
    let stamp = gds_drive::http::rfc3339(std::time::SystemTime::now());
    let stamp = stamp[..19].replace('T', " ").replace(':', "-");
    let (dir, name) = split(rel);
    let renamed = match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{} (conflict {host} {stamp}){}", &name[..dot], &name[dot..]),
        _ => format!("{name} (conflict {host} {stamp})"),
    };
    if dir.is_empty() { renamed } else { format!("{dir}/{renamed}") }
}

/// Errors that make the rest of the pass pointless.
fn stops_pass(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<DriveError>()
        .is_some_and(|e| matches!(e.kind, ErrorKind::Auth | ErrorKind::Quota | ErrorKind::Transient))
}

struct Pass<'a> {
    engine: &'a Engine,
    root: &'a RootConfig,
    local: BTreeMap<String, Local>,
}

/// What an action changed, to be recorded afterwards.
#[derive(Default)]
struct Outcome {
    base: Vec<(String, Base)>,
    forget: Vec<String>,
    upsert: Vec<RemoteFile>,
    remove: Vec<String>,
    log: Option<(&'static str, String)>,
}

impl Pass<'_> {
    fn full(&self, rel: &str) -> Result<PathBuf> {
        safe_path(&self.root.local_path, rel)
    }

    fn parent_id(&self, rel: &str) -> Result<String> {
        let (dir, _) = split(rel);
        if dir.is_empty() {
            return Ok(self.root.remote_folder_id.clone());
        }
        let base = self.engine.db.base(&self.root.id)?;
        base.get(dir)
            .map(|b| b.file_id.clone())
            .with_context(|| format!("the folder {dir} is not on Drive yet"))
    }

    fn entry(&self, file_id: &str, local: &Local, md5: Option<String>) -> Base {
        Base {
            file_id: file_id.into(),
            is_dir: local.is_dir,
            md5,
            size: local.size,
            mtime_ns: local.mtime_ns,
            inode: local.inode,
        }
    }

    /// Downloads beside the target, checks the content, then moves it in place.
    async fn fetch(&self, id: &str, rel: &str, expect: Option<&Local>) -> Result<Outcome> {
        let drive = &self.engine.drive;
        let meta = drive.get(id).await?;
        let target = self.full(rel)?;
        let tmp_dir = self.root.local_path.join(PRIVATE_DIR).join("tmp");
        std::fs::create_dir_all(&tmp_dir)?;
        let tmp = tmp_dir.join(format!("{}.gdsync-tmp", uuid::Uuid::new_v4()));
        let result = async {
            drive.download(id, &tmp).await?;
            let md5 = gds_core::md5_file(&tmp)?;
            if meta.md5.as_deref().is_some_and(|m| m != md5) {
                return Err(DriveError::new(ErrorKind::Permanent, "download did not match its checksum").into());
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if !unchanged(&target, expect) {
                bail!("{rel} changed while downloading");
            }
            if expect.is_none() {
                // Never overwrites a file that appeared meanwhile.
                match std::fs::hard_link(&tmp, &target) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(e.into()),
                    Err(_) => std::fs::rename(&tmp, &target)?,
                }
            } else {
                std::fs::rename(&tmp, &target)?;
            }
            Ok::<_, anyhow::Error>(md5)
        }
        .await;
        let _ = std::fs::remove_file(&tmp);
        let md5 = result?;
        let local = stat(&target).context("downloaded file disappeared")?;
        Ok(Outcome {
            base: vec![(rel.into(), self.entry(id, &local, Some(md5)))],
            upsert: vec![meta],
            log: Some(("downloaded", rel.into())),
            ..Default::default()
        })
    }

    async fn upload(&self, rel: &str, id: Option<&str>) -> Result<Outcome> {
        let path = self.full(rel)?;
        let seen = self.local.get(rel).context("file vanished")?;
        let drive = &self.engine.drive;
        let target = match id {
            Some(id) => {
                // In two-way mode never overwrite an edit we have not seen.
                if self.root.mode == SyncMode::TwoWay {
                    let current = drive.get(id).await?;
                    let known = self.engine.db.base(&self.root.id)?.get(rel).and_then(|b| b.md5.clone());
                    if current.md5 != known {
                        bail!("{rel} also changed on Drive; it will be checked again");
                    }
                }
                Target::Existing { id: id.into() }
            }
            None => Target::New {
                parent: self.parent_id(rel)?,
                name: remote::drive_name(split(rel).1),
            },
        };
        let uploaded = drive.upload(&target, &path).await?;
        // The base records what was sent; a later edit shows up as a new change.
        let md5 = uploaded.md5.clone().or_else(|| seen.md5.clone());
        Ok(Outcome {
            base: vec![(rel.into(), self.entry(&uploaded.id, seen, md5))],
            upsert: vec![uploaded],
            log: Some((if id.is_some() { "updated" } else { "uploaded" }, rel.into())),
            ..Default::default()
        })
    }

    async fn apply(&self, action: &Action) -> Result<Outcome> {
        let quiet = matches!(action, Action::Link { .. } | Action::Forget { .. } | Action::Problem { .. });
        let set = |on: bool| {
            let mut active = self.engine.active.lock().unwrap_or_else(|p| p.into_inner());
            if on && !quiet {
                active.insert(action.path().into());
            } else {
                active.remove(action.path());
            }
        };
        set(true);
        let result = self.perform(action).await;
        set(false);
        result
    }

    async fn perform(&self, action: &Action) -> Result<Outcome> {
        let drive = &self.engine.drive;
        let mut out = Outcome::default();
        match action {
            Action::Upload { path, id } => return self.upload(path, id.as_deref()).await,
            Action::Download { path, id } => return self.fetch(id, path, self.local.get(path)).await,
            Action::Conflict { path, id } => {
                let copy = conflict_name(path);
                let from = self.full(path)?;
                if !unchanged(&from, self.local.get(path)) {
                    bail!("{path} is still changing");
                }
                std::fs::rename(&from, self.full(&copy)?)?;
                out = self.fetch(id, path, None).await?;
                out.log = Some(("conflict", path.clone()));
                self.engine.db.raise_issue(
                    &self.root.id,
                    "conflict",
                    path,
                    &format!("changed in both places; your version was kept as {copy}"),
                )?;
            }
            Action::MkdirRemote { path } => {
                let parent = self.parent_id(path)?;
                let folder = drive.create_folder(&parent, &remote::drive_name(split(path).1)).await?;
                let local = self.local.get(path).context("folder vanished")?;
                out.base.push((path.clone(), self.entry(&folder.id, local, None)));
                out.upsert.push(folder);
                out.log = Some(("created on Drive", path.clone()));
            }
            Action::MkdirLocal { path, id } => {
                let full = self.full(path)?;
                std::fs::create_dir_all(&full)?;
                let local = stat(&full).context("folder vanished")?;
                out.base.push((path.clone(), self.entry(id, &local, None)));
            }
            Action::MoveRemote { from, to, id } => {
                let current = drive.get(id).await?;
                let (old_dir, _) = split(from);
                let (new_dir, new_name) = split(to);
                let mut patch = MetaPatch {
                    name: Some(remote::drive_name(new_name)),
                    ..Default::default()
                };
                if old_dir != new_dir {
                    let old = current.parent.clone().context("item has no parent")?;
                    let new = self.parent_id(to)?;
                    if old != new {
                        patch.reparent = Some((new, old));
                    }
                }
                let moved = drive.update(id, &patch).await?;
                self.engine.db.move_base(&self.root.id, from, to)?;
                out.upsert.push(moved);
                out.log = Some(("moved on Drive", format!("{from} → {to}")));
            }
            Action::MoveLocal { from, to } => {
                let source = self.full(from)?;
                let target = self.full(to)?;
                if stat(&target).is_some() {
                    bail!("{to} already exists");
                }
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::rename(source, target)?;
                self.engine.db.move_base(&self.root.id, from, to)?;
                out.log = Some(("moved", format!("{from} → {to}")));
            }
            Action::Link { path, id } => {
                let local = self.local.get(path).context("file vanished")?;
                out.base.push((path.clone(), self.entry(id, local, local.md5.clone())));
            }
            Action::Forget { path } => out.forget.push(path.clone()),
            Action::TrashRemote { path, id, is_dir } => {
                // A file replaced by a folder (or the reverse) may still go.
                if stat(&self.full(path)?).is_some_and(|now| now.is_dir == *is_dir) {
                    bail!("{path} is back; not deleting it");
                }
                out.forget.push(path.clone());
                // A folder holding things we do not sync stays on Drive.
                if !*is_dir || drive.list_children(id).await?.is_empty() {
                    let patch = MetaPatch { trashed: Some(true), ..Default::default() };
                    match drive.update(id, &patch).await {
                        Ok(_) => {}
                        Err(e) if e.kind == ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                    out.remove.push(id.clone());
                    out.log = Some(("moved to Drive trash", path.clone()));
                }
            }
            Action::TrashLocal { path, is_dir } => {
                let full = self.full(path)?;
                out.forget.push(path.clone());
                if *is_dir {
                    remove_links(&full);
                    // Fails on purpose when excluded files remain inside.
                    if std::fs::remove_dir(&full).is_ok() {
                        out.log = Some(("removed", path.clone()));
                    }
                } else if stat(&full).is_some() {
                    if !unchanged(&full, self.local.get(path)) {
                        bail!("{path} changed; not deleting it");
                    }
                    self.engine.trash.put(&full)?;
                    out.log = Some(("moved to trash", path.clone()));
                }
            }
            Action::Problem { path, detail } => bail!("{path}: {detail}"),
        }
        Ok(out)
    }

    /// Records the result of one action.
    fn record(&self, action: &Action, result: Result<Outcome>, report: &mut PassReport) -> Result<()> {
        let db = &self.engine.db;
        let root = &self.root.id;
        match result {
            Ok(out) => {
                for (path, base) in &out.base {
                    db.put_base(root, path, base)?;
                }
                for path in &out.forget {
                    db.delete_base(root, path)?;
                }
                db.update_mirror(&out.upsert, &out.remove)?;
                // The renamed local copy is uploaded by the next pass.
                // A replaced kind is uploaded on the next pass too.
                report.again |= matches!(action, Action::Conflict { .. })
                    || matches!(action, Action::TrashRemote { path, .. } if self.local.contains_key(path));
                if let Some((verb, path)) = out.log {
                    db.log(root, verb, &path, "")?;
                    report.changed += 1;
                }
                db.succeeded(root, action.path())?;
                db.clear_issue(root, "error", action.path())?;
            }
            Err(e) if stops_pass(&e) => return Err(e),
            Err(e) => {
                let attempts = db.failed(root, action.path())?;
                let permanent = e
                    .downcast_ref::<DriveError>()
                    .is_some_and(|d| d.kind == ErrorKind::Permanent);
                tracing::warn!(attempts, "{}: {e:#}", action.path());
                if permanent || attempts >= 3 || matches!(action, Action::Problem { .. }) {
                    db.raise_issue(root, "error", action.path(), &format!("{e:#}"))?;
                }
            }
        }
        Ok(())
    }
}

fn remove_links(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if [".gdoc.desktop", ".gsheet.desktop", ".gslides.desktop", ".glink.desktop"]
            .iter()
            .any(|s| name.ends_with(s))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn write_links(root: &Path, docs: &[NativeDoc]) {
    for doc in docs {
        let Ok(path) = safe_path(root, &doc.path) else { continue };
        if path.parent().is_some_and(Path::is_dir) && stat(&path).is_none() {
            let name = split(&doc.path).1;
            let text = format!("[Desktop Entry]\nType=Link\nName={name}\nURL={}\nIcon=text-html\n", doc.url);
            let _ = std::fs::write(path, text);
        }
    }
}

impl Engine {
    /// Brings the Drive mirror up to date for the configured folders.
    pub async fn refresh_remote(&self, config: &Config) -> Result<()> {
        let drive = self.drive.as_ref();
        let roots: Vec<String> = config.roots.iter().map(|r| r.remote_folder_id.clone()).collect();
        let cursor = match self.db.get("cursor")?.filter(|c| !c.is_empty()) {
            Some(c) => c,
            None => {
                // Taken before listing, so nothing that happens meanwhile is lost.
                let token = drive.start_page_token().await?;
                // Entries from before the gap may describe files that are gone.
                self.db.clear_mirror()?;
                self.db.set("cursor", &token)?;
                for r in &config.roots {
                    self.db.set(&format!("listed:{}", r.id), "")?;
                }
                token
            }
        };
        for root in &config.roots {
            let key = format!("listed:{}", root.id);
            if self.db.get(&key)?.as_deref() != Some(root.remote_folder_id.as_str()) {
                let files = remote::list_subtree(drive, &root.remote_folder_id).await?;
                self.db.update_mirror(&files, &[])?;
                self.db.set(&key, &root.remote_folder_id)?;
            }
        }
        let (changes, next) = drive.changes(&cursor).await?;
        if !changes.is_empty() {
            let mirror: Mirror = self.db.mirror()?;
            let (mut upsert, remove, new_folders) = remote::apply_changes(&mirror, &roots, changes);
            for folder in new_folders {
                upsert.extend(remote::list_subtree(drive, &folder).await?);
            }
            self.db.update_mirror(&upsert, &remove)?;
        }
        self.db.set("cursor", &next)?;
        Ok(())
    }

    /// Syncs one folder. `on_dir` is told about every folder before it is read.
    pub async fn sync_root(
        &self,
        config: &Config,
        root: &RootConfig,
        confirm_deletes: bool,
        on_dir: &mut (dyn FnMut(&Path) + Send),
    ) -> Result<PassReport> {
        prepare_root(&self.db, root)?;
        // Without this a trashed Drive folder would look like "everything was deleted".
        let top = self.drive.get(&root.remote_folder_id).await?;
        if top.trashed {
            bail!("the Drive folder {} is in the trash", root.remote_path);
        }

        let rules = IgnoreRules::new(config, root);
        let mut base = self.db.base(&root.id)?;
        let scan = scan::scan(&root.local_path, &rules, &base, self.settle, on_dir)
            .with_context(|| format!("cannot read {}", root.local_path.display()))?;
        for (path, detail) in &scan.problems {
            self.db.raise_issue(&root.id, "error", path, detail)?;
        }
        let tree = remote::tree(&self.db.mirror()?, &root.remote_folder_id, &rules);
        let mut local = scan.entries;
        let mut remote_entries = tree.entries;

        // A new exclusion rule must never delete anything: just stop tracking.
        let excluded: Vec<String> = base
            .iter()
            .filter(|(p, b)| rules.is_ignored(Path::new(p), b.is_dir))
            .map(|(p, _)| p.clone())
            .collect();
        for path in excluded {
            base.remove(&path);
            self.db.delete_base(&root.id, &path)?;
        }
        // Leave alone whatever could not be examined or is waiting to retry.
        let mut hidden: HashSet<String> = scan.skipped.into_iter().collect();
        hidden.extend(self.db.waiting(&root.id)?);
        if !hidden.is_empty() {
            let visible = |p: &String| !hidden.iter().any(|h| p == h || under(p, h));
            local.retain(|p, _| visible(p));
            remote_entries.retain(|p, _| visible(p));
            base.retain(|p, _| visible(p));
        }

        let tracked = base.len();
        let options = Options { mode: root.mode, propagate_deletes: root.propagate_deletes };
        let mut actions = plan::plan(local.clone(), remote_entries, base, options).actions;

        let mut report = PassReport { again: scan.unsettled, ..Default::default() };
        let deletes = actions.iter().filter(|a| a.is_delete()).count();
        if !confirm_deletes && plan::is_mass_delete(deletes, tracked, config.mass_delete_limit) {
            actions.retain(|a| !a.is_delete());
            report.held_deletes = deletes;
            self.db.raise_issue(
                &root.id,
                "mass_delete",
                "",
                &format!("{deletes} items would be deleted. Confirm to continue."),
            )?;
        } else {
            self.db.clear_issue(&root.id, "mass_delete", "")?;
        }

        // Moves rewrite the paths the later actions refer to.
        for action in &actions {
            if let Action::MoveLocal { from, to } = action {
                let moved: Vec<(String, Local)> = local
                    .iter()
                    .filter(|(p, _)| *p == from || under(p, from))
                    .map(|(p, l)| (format!("{to}{}", &p[from.len()..]), l.clone()))
                    .collect();
                local.extend(moved);
            }
        }
        let pass = Pass { engine: self, root, local };

        let transfers = |a: &Action| matches!(a, Action::Upload { .. } | Action::Download { .. });
        let first = actions.iter().position(transfers).unwrap_or(actions.len());
        let (before, rest) = actions.split_at(first);
        let stopped = || self.stop.load(Ordering::Relaxed);
        for action in before {
            if stopped() {
                break;
            }
            let result = pass.apply(action).await;
            pass.record(action, result, &mut report)?;
        }
        let (parallel, serial): (Vec<&Action>, Vec<&Action>) = rest.iter().partition(|a| transfers(a));
        let mut running = futures_util::stream::iter(parallel)
            .take_while(|_| std::future::ready(!stopped()))
            .map(|action| {
                let pass = &pass;
                async move { (action, pass.apply(action).await) }
            })
            .buffer_unordered(PARALLEL_TRANSFERS);
        while let Some((action, result)) = running.next().await {
            pass.record(action, result, &mut report)?;
        }
        drop(running);
        for action in serial {
            if stopped() {
                break;
            }
            let result = pass.apply(action).await;
            pass.record(action, result, &mut report)?;
        }

        if root.mode == SyncMode::TwoWay && root.link_google_docs {
            write_links(&root.local_path, &tree.docs);
        }
        for entry in pass.local.values().filter(|l| !l.is_dir) {
            report.files += 1;
            report.bytes += entry.size;
        }
        Ok(report)
    }
}
