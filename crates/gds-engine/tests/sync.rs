//! End to end: real folders on disk against an in-memory Drive.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gds_core::config::{Config, RootConfig, SyncMode};
use gds_drive::fake::FakeDrive;
use gds_drive::{DriveApi, ErrorKind};
use gds_engine::db::Db;
use gds_engine::{Engine, PassReport, Trash};

struct World {
    dir: tempfile::TempDir,
    drive: Arc<FakeDrive>,
    engine: Engine,
    config: Config,
    remote: String,
}

impl World {
    async fn new(mode: SyncMode) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("folder");
        std::fs::create_dir(&local).unwrap();
        let drive = Arc::new(FakeDrive::new());
        let remote = drive.create_folder("root", "backup").await.unwrap().id;
        let engine = Engine {
            db: Arc::new(Db::open(&dir.path().join("state.db")).unwrap()),
            drive: drive.clone(),
            trash: Trash::Directory(dir.path().join("trash")),
            settle: Duration::ZERO,
            stop: Default::default(),
            active: Default::default(),
        };
        let mut config = Config::default();
        config.roots.push(RootConfig {
            local_path: local,
            remote_folder_id: remote.clone(),
            mode,
            ..Default::default()
        });
        Self { dir, drive, engine, config, remote }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.config.roots[0].local_path.join(rel)
    }

    fn write(&self, rel: &str, data: &str) {
        std::fs::create_dir_all(self.path(rel).parent().unwrap()).unwrap();
        std::fs::write(self.path(rel), data).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).unwrap()
    }

    async fn try_sync(&self, confirm: bool) -> anyhow::Result<PassReport> {
        self.engine.refresh_remote(&self.config).await?;
        self.engine
            .sync_root(&self.config, &self.config.roots[0], confirm, &mut |_: &Path| {})
            .await
    }

    /// One pass, then checks that a second pass finds nothing to do.
    async fn sync(&self) -> PassReport {
        let mut report = self.try_sync(false).await.unwrap();
        if report.again {
            report = self.try_sync(false).await.unwrap();
        }
        let again = self.try_sync(false).await.unwrap();
        assert_eq!(again.changed, 0, "sync did not settle: {:?}", self.engine.db.activity(10).unwrap());
        report
    }

    fn remote_files(&self) -> Vec<String> {
        self.drive.tree(&self.remote).into_keys().collect()
    }

    fn id(&self, rel: &str) -> String {
        self.drive.find(&self.remote, rel).unwrap_or_else(|| panic!("{rel} not on Drive")).id
    }
}

#[tokio::test]
async fn backup_uploads_updates_moves_and_trashes() {
    let w = World::new(SyncMode::Backup).await;
    w.write("a.txt", "one");
    w.write("sub/deep/b.txt", "two");
    w.write("node_modules/x.js", "no");
    w.write("tmp~", "no");
    w.sync().await;
    assert_eq!(w.remote_files(), ["a.txt", "sub/", "sub/deep/", "sub/deep/b.txt"]);

    let id = w.id("a.txt");
    w.write("a.txt", "one changed");
    w.sync().await;
    assert_eq!(w.id("a.txt"), id, "updated in place");
    assert_eq!(w.drive.tree(&w.remote)["a.txt"], "one changed");

    // A rename must not re-upload.
    let uploads = w.drive.upload_count();
    let deep = w.id("sub/deep/b.txt");
    std::fs::rename(w.path("sub"), w.path("renamed")).unwrap();
    std::fs::rename(w.path("a.txt"), w.path("renamed/a2.txt")).unwrap();
    w.sync().await;
    assert_eq!(w.remote_files(), ["renamed/", "renamed/a2.txt", "renamed/deep/", "renamed/deep/b.txt"]);
    assert_eq!(w.id("renamed/a2.txt"), id);
    assert_eq!(w.id("renamed/deep/b.txt"), deep);
    assert_eq!(w.drive.upload_count(), uploads);

    std::fs::remove_dir_all(w.path("renamed/deep")).unwrap();
    w.sync().await;
    assert_eq!(w.remote_files(), ["renamed/", "renamed/a2.txt"]);
    assert!(w.drive.is_trashed(&deep), "trashed, not destroyed");
}

#[tokio::test]
async fn excluding_something_never_deletes_it_from_drive() {
    let mut w = World::new(SyncMode::Backup).await;
    w.write("keep/a.txt", "a");
    w.write("b.log", "b");
    w.sync().await;
    w.config.roots[0].ignore = vec!["keep/".into(), "*.log".into()];
    w.sync().await;
    assert_eq!(w.remote_files(), ["b.log", "keep/", "keep/a.txt"]);
}

#[tokio::test]
async fn backup_without_delete_propagation_keeps_drive_copy() {
    let mut w = World::new(SyncMode::Backup).await;
    w.config.roots[0].propagate_deletes = false;
    w.write("a.txt", "a");
    w.sync().await;
    std::fs::remove_file(w.path("a.txt")).unwrap();
    w.sync().await;
    assert_eq!(w.remote_files(), ["a.txt"]);
}

#[tokio::test]
async fn backup_ignores_remote_edits_and_restores_remote_deletes() {
    let w = World::new(SyncMode::Backup).await;
    w.write("a.txt", "mine");
    w.sync().await;
    w.drive.edit(&w.id("a.txt"), "theirs");
    w.sync().await;
    assert_eq!(w.read("a.txt"), "mine");
    let patch = gds_drive::MetaPatch { trashed: Some(true), ..Default::default() };
    w.drive.update(&w.id("a.txt"), &patch).await.unwrap();
    w.sync().await;
    assert_eq!(w.drive.tree(&w.remote)["a.txt"], "mine");
}

#[tokio::test]
async fn missing_folder_blocks_instead_of_deleting() {
    let w = World::new(SyncMode::TwoWay).await;
    w.write("a.txt", "a");
    w.sync().await;
    // Like an unmounted disk: the mount point is there but empty.
    std::fs::remove_dir_all(w.path("")).unwrap();
    std::fs::create_dir(w.path("")).unwrap();
    let error = w.try_sync(true).await.unwrap_err();
    assert!(error.to_string().contains("missing"), "{error}");
    assert_eq!(w.remote_files(), ["a.txt"]);
}

#[tokio::test]
async fn mass_delete_waits_for_confirmation() {
    let mut w = World::new(SyncMode::Backup).await;
    w.config.mass_delete_limit = 5;
    for i in 0..8 {
        w.write(&format!("f{i}"), "x");
    }
    w.sync().await;
    for i in 0..8 {
        std::fs::remove_file(w.path(&format!("f{i}"))).unwrap();
    }
    assert_eq!(w.try_sync(false).await.unwrap().held_deletes, 8);
    assert_eq!(w.remote_files().len(), 8);
    assert_eq!(w.engine.db.issues().unwrap()[0].kind, "mass_delete");
    w.try_sync(true).await.unwrap();
    assert!(w.remote_files().is_empty());
    assert!(w.engine.db.issues().unwrap().is_empty());
}

#[tokio::test]
async fn two_way_downloads_edits_moves_and_deletes() {
    let w = World::new(SyncMode::TwoWay).await;
    let folder = w.drive.create_folder(&w.remote, "docs").await.unwrap().id;
    let file = w.drive.put(&folder, "r.txt", "from drive").id;
    w.drive.put_native(&w.remote, "Plan");
    w.sync().await;
    assert_eq!(w.read("docs/r.txt"), "from drive");
    assert!(w.read("Plan.gdoc.desktop").contains("docs.google.com/document/d/"));

    w.drive.edit(&file, "edited on drive");
    w.sync().await;
    assert_eq!(w.read("docs/r.txt"), "edited on drive");

    let patch = gds_drive::MetaPatch { name: Some("s.txt".into()), ..Default::default() };
    w.drive.update(&file, &patch).await.unwrap();
    w.sync().await;
    assert_eq!(w.read("docs/s.txt"), "edited on drive");
    assert!(!w.path("docs/r.txt").exists());

    let trash = gds_drive::MetaPatch { trashed: Some(true), ..Default::default() };
    w.drive.update(&folder, &trash).await.unwrap();
    w.sync().await;
    assert!(!w.path("docs").exists());
    let trashed = std::fs::read_dir(w.dir.path().join("trash")).unwrap().count();
    assert_eq!(trashed, 1, "local copy went to the trash");
    assert_eq!(w.remote_files(), ["Plan"], "the link file was never uploaded");
}

#[tokio::test]
async fn two_way_conflict_keeps_both() {
    let w = World::new(SyncMode::TwoWay).await;
    w.write("n.txt", "start");
    w.sync().await;
    w.write("n.txt", "local edit");
    w.drive.edit(&w.id("n.txt"), "remote edit");
    w.sync().await;
    assert_eq!(w.read("n.txt"), "remote edit");
    let tree = w.drive.tree(&w.remote);
    let copy = tree.keys().find(|k| k.contains("(conflict ")).expect("conflict copy on Drive");
    assert_eq!(tree[copy], "local edit");
    assert_eq!(w.read(copy), "local edit");
}

#[tokio::test]
async fn two_way_edit_beats_delete() {
    let w = World::new(SyncMode::TwoWay).await;
    w.write("d/a.txt", "a");
    w.write("b.txt", "b");
    w.sync().await;
    // Folder deleted here while a file is added to it on Drive.
    std::fs::remove_dir_all(w.path("d")).unwrap();
    w.drive.put(&w.id("d"), "new.txt", "new");
    // File deleted on Drive while edited here.
    let patch = gds_drive::MetaPatch { trashed: Some(true), ..Default::default() };
    w.drive.update(&w.id("b.txt"), &patch).await.unwrap();
    w.write("b.txt", "b edited");
    w.sync().await;
    assert_eq!(w.read("d/new.txt"), "new");
    assert_eq!(w.drive.tree(&w.remote)["b.txt"], "b edited");
    assert!(!w.remote_files().contains(&"d/a.txt".to_string()));
}

#[tokio::test]
async fn duplicate_names_and_slashes_on_drive() {
    let w = World::new(SyncMode::TwoWay).await;
    w.drive.put(&w.remote, "same.txt", "first");
    w.drive.put(&w.remote, "same.txt", "second");
    w.drive.put(&w.remote, "a/b", "slash");
    w.drive.put(&w.remote, "..", "nasty");
    w.sync().await;
    assert_eq!(w.read("same.txt"), "first");
    let other = std::fs::read_dir(w.path(""))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .find(|n| n.starts_with("same ["))
        .expect("second copy");
    assert_eq!(w.read(&other), "second");
    assert_eq!(w.read("a\u{2215}b"), "slash");
    assert!(!w.dir.path().join("..").join("nasty").exists());
}

#[tokio::test]
async fn symlinks_and_unreadable_folders_are_left_alone() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let w = World::new(SyncMode::Backup).await;
    w.write("locked/secret.txt", "s");
    w.write("l.txt", "l");
    w.sync().await;
    std::fs::set_permissions(w.path("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::remove_file(w.path("l.txt")).unwrap();
    symlink("/etc/hostname", w.path("l.txt")).unwrap();
    w.try_sync(true).await.unwrap();
    std::fs::set_permissions(w.path("locked"), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(w.remote_files(), ["l.txt", "locked/", "locked/secret.txt"]);
    assert_eq!(w.drive.tree(&w.remote)["l.txt"], "l");
}

#[tokio::test]
async fn network_trouble_stops_the_pass_and_recovers() {
    let w = World::new(SyncMode::Backup).await;
    w.write("a.txt", "a");
    w.engine.refresh_remote(&w.config).await.unwrap();
    w.drive.fail_next(ErrorKind::Transient);
    assert!(w.try_sync(false).await.is_err());
    w.sync().await;
    assert_eq!(w.remote_files(), ["a.txt"]);
}

#[tokio::test]
async fn folder_appearing_on_drive_brings_its_contents() {
    let w = World::new(SyncMode::TwoWay).await;
    w.sync().await;
    let outside = w.drive.create_folder("root", "outside").await.unwrap().id;
    w.drive.put(&outside, "in.txt", "moved in");
    w.sync().await;
    let patch = gds_drive::MetaPatch {
        reparent: Some((w.remote.clone(), "root".into())),
        ..Default::default()
    };
    w.drive.update(&outside, &patch).await.unwrap();
    w.sync().await;
    assert_eq!(w.read("outside/in.txt"), "moved in");
}

/// Random edits on both sides must always converge, without losing content.
#[tokio::test]
async fn random_edits_converge() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for round in 0..150 {
        let w = World::new(SyncMode::TwoWay).await;
        let dirs = ["", "a/", "a/b/", "c/"];
        let mut counter = 0;
        for step in 0..14 {
            for _ in 0..1 + random(4) {
                counter += 1;
                let rel = format!("{}f{}", dirs[random(4) as usize], random(4));
                let text = format!("v{counter}");
                let patch = |p| async move { p };
                match random(8) {
                    0 | 1 => {
                        if !w.path(&rel).is_dir() {
                            w.write(&rel, &text);
                        }
                    }
                    2 => {
                        let _ = std::fs::remove_file(w.path(&rel));
                    }
                    3 => {
                        let dir = w.path(["a", "a/b", "c"][random(3) as usize]);
                        let _ = std::fs::remove_dir_all(dir);
                    }
                    4 => {
                        let to = w.path(&format!("{}f{}", dirs[random(4) as usize], random(4)));
                        if !to.exists() && to.parent().unwrap().is_dir() {
                            let _ = std::fs::rename(w.path(&rel), to);
                        }
                    }
                    5 => {
                        if let Some(f) = w.drive.find(&w.remote, &rel) {
                            w.drive.edit(&f.id, &text);
                        } else {
                            let name = format!("f{}", 4 + random(3));
                            if w.drive.find(&w.remote, &name).is_none() {
                                w.drive.put(&w.remote, &name, &text);
                            }
                        }
                    }
                    6 => {
                        if let Some(f) = w.drive.find(&w.remote, &rel) {
                            let p = gds_drive::MetaPatch { trashed: Some(true), ..Default::default() };
                            w.drive.update(&f.id, &patch(p).await).await.unwrap();
                        }
                    }
                    _ => {
                        if let Some(f) = w.drive.find(&w.remote, &rel) {
                            let name = format!("g{}", random(4));
                            let sibling = match rel.rsplit_once('/') {
                                Some((dir, _)) => format!("{dir}/{name}"),
                                None => name.clone(),
                            };
                            if w.drive.find(&w.remote, &sibling).is_none() {
                                let p = gds_drive::MetaPatch { name: Some(name), ..Default::default() };
                                w.drive.update(&f.id, &p).await.unwrap();
                            }
                        }
                    }
                }
            }
            let mut settled = false;
            for _ in 0..6 {
                let report = w.try_sync(true).await.unwrap();
                if report.changed == 0 && !report.again {
                    settled = true;
                    break;
                }
            }
            assert!(settled, "round {round} step {step} never settled: {:?}", w.engine.db.activity(12).unwrap());
            assert_eq!(local_tree(&w.path("")), w.drive.tree(&w.remote), "round {round} step {step} diverged");
        }
    }
}

fn local_tree(root: &Path) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().to_str().unwrap().to_string();
            if rel == ".gdrive-sync" {
                continue;
            }
            if path.is_dir() {
                out.insert(format!("{rel}/"), String::new());
                stack.push(path);
            } else {
                out.insert(rel, std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    out
}

#[tokio::test]
async fn a_file_replaced_by_a_folder_is_followed() {
    for mode in [SyncMode::Backup, SyncMode::TwoWay] {
        let w = World::new(mode).await;
        w.write("x", "file");
        w.sync().await;
        std::fs::remove_file(w.path("x")).unwrap();
        w.write("x/inner.txt", "now a folder");
        w.sync().await;
        assert_eq!(w.remote_files(), ["x/", "x/inner.txt"], "{mode:?}");
    }
}

#[tokio::test]
async fn an_expired_cursor_forgets_stale_entries() {
    let w = World::new(SyncMode::TwoWay).await;
    let id = w.drive.put(&w.remote, "a.txt", "a").id;
    w.sync().await;
    // Deleted during a gap in the change feed.
    let patch = gds_drive::MetaPatch { trashed: Some(true), ..Default::default() };
    w.drive.update(&id, &patch).await.unwrap();
    w.engine.db.set("cursor", "").unwrap();
    w.sync().await;
    assert!(!w.path("a.txt").exists());
}
