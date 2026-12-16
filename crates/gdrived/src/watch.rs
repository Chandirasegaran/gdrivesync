//! inotify, one non-recursive watch per included folder.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use gds_core::PRIVATE_DIR;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc::UnboundedSender;

pub struct FolderWatcher {
    inner: Option<RecommendedWatcher>,
    watched: HashSet<PathBuf>,
    seen: HashSet<PathBuf>,
    /// The kernel watch limit was reached; polling covers the rest.
    pub limit_hit: bool,
}

impl FolderWatcher {
    pub fn new(wake: UnboundedSender<()>) -> Self {
        let inner = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let relevant = match &event {
                // Reading a file must not trigger a sync, or hashing would loop.
                Ok(e) => {
                    !matches!(e.kind, EventKind::Access(_))
                        && !e.paths.iter().all(|p| p.components().any(|c| c.as_os_str() == PRIVATE_DIR))
                }
                // An overflow or similar: rescan to be safe.
                Err(_) => true,
            };
            if relevant {
                let _ = wake.send(());
            }
        });
        if let Err(e) = &inner {
            tracing::warn!("file watching unavailable, polling instead: {e}");
        }
        Self { inner: inner.ok(), watched: HashSet::new(), seen: HashSet::new(), limit_hit: false }
    }

    /// Called for every folder during a scan. Re-adding is cheap and covers
    /// folders that were deleted and created again.
    pub fn add(&mut self, dir: &Path) {
        let Some(inner) = &mut self.inner else { return };
        match inner.watch(dir, RecursiveMode::NonRecursive) {
            Ok(()) => {
                self.watched.insert(dir.to_path_buf());
                self.seen.insert(dir.to_path_buf());
            }
            Err(e) => {
                if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) {
                    self.limit_hit = true;
                }
                tracing::debug!("cannot watch a folder: {e}");
            }
        }
    }

    /// Drops watches on folders the last full round did not visit.
    pub fn prune(&mut self) {
        if let Some(inner) = &mut self.inner {
            for gone in self.watched.difference(&self.seen) {
                let _ = inner.unwatch(gone);
            }
        }
        self.watched = std::mem::take(&mut self.seen);
    }
}
