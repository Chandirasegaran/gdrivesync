//! User settings, stored as TOML. Secrets never go here.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncMode {
    /// Upload only; the local folder is the source of truth.
    #[default]
    Backup,
    /// Changes flow in both directions.
    TwoWay,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RootConfig {
    pub id: String,
    pub local_path: PathBuf,
    pub remote_folder_id: String,
    /// Human readable Drive location, for display only.
    pub remote_path: String,
    pub mode: SyncMode,
    /// Backup mode: move the Drive copy to trash when the local file is deleted.
    pub propagate_deletes: bool,
    /// gitignore-style patterns, applied relative to the folder.
    pub ignore: Vec<String>,
    pub use_gitignore: bool,
    pub include_hidden: bool,
    pub max_file_mb: Option<u64>,
    /// Write a link file for each Google Doc/Sheet/Slide (two-way mode).
    pub link_google_docs: bool,
    pub paused: bool,
}

impl Default for RootConfig {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            local_path: PathBuf::new(),
            remote_folder_id: String::new(),
            remote_path: String::new(),
            mode: SyncMode::Backup,
            propagate_deletes: true,
            ignore: Vec::new(),
            use_gitignore: false,
            include_hidden: true,
            max_file_mb: None,
            link_google_docs: true,
            paused: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// OAuth "Desktop app" client ID. The secret is kept in the keyring.
    pub client_id: String,
    /// Exclusions applied to every folder.
    pub global_ignore: Vec<String>,
    /// 0 means unlimited.
    pub upload_kib_per_sec: u64,
    pub download_kib_per_sec: u64,
    pub poll_seconds: u64,
    pub paused: bool,
    /// Unix time at which a timed pause ends.
    pub paused_until: Option<i64>,
    /// A sync pass that would delete more than this many items waits for confirmation.
    pub mass_delete_limit: usize,
    /// Wait while the network connection is metered.
    pub pause_on_metered: bool,
    pub roots: Vec<RootConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            global_ignore: DEFAULT_EXCLUDES.iter().map(|s| s.to_string()).collect(),
            upload_kib_per_sec: 0,
            download_kib_per_sec: 0,
            poll_seconds: 30,
            paused: false,
            paused_until: None,
            mass_delete_limit: 50,
            pause_on_metered: true,
            roots: Vec::new(),
        }
    }
}

pub const DEFAULT_EXCLUDES: &[&str] = &[
    "node_modules/", ".venv/", "venv/", "__pycache__/", ".tox/", ".gradle/", ".cache/", ".next/",
];

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("invalid config {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Atomic write with owner-only permissions.
    pub fn save(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let dir = path.parent().context("config path has no parent")?;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let tmp = path.with_extension("toml.tmp");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(toml::to_string_pretty(self)?.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn root(&self, id: &str) -> Option<&RootConfig> {
        self.roots.iter().find(|r| r.id == id)
    }

    /// Rejects folders that would sync the same files twice or far too much.
    pub fn check_new_root(&self, path: &Path) -> Result<PathBuf> {
        let path = path
            .canonicalize()
            .with_context(|| format!("{} does not exist", path.display()))?;
        if !path.is_dir() {
            bail!("{} is not a folder", path.display());
        }
        let home = crate::paths::home();
        if path == Path::new("/") || home.starts_with(&path) {
            bail!("choose a folder inside your home, not {}", path.display());
        }
        for own in [crate::paths::config_dir(), crate::paths::data_dir()] {
            if own.starts_with(&path) || path.starts_with(&own) {
                bail!("{} contains this app's own data", path.display());
            }
        }
        for r in &self.roots {
            if r.local_path.starts_with(&path) || path.starts_with(&r.local_path) {
                bail!("{} overlaps with {}", path.display(), r.local_path.display());
            }
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("c/config.toml");
        let sub = dir.path().join("docs/sub");
        std::fs::create_dir_all(&sub).unwrap();
        let mut config = Config::default();
        config.roots.push(RootConfig {
            local_path: dir.path().join("docs").canonicalize().unwrap(),
            max_file_mb: Some(5),
            ..Default::default()
        });
        config.save(&file).unwrap();
        assert_eq!(Config::load(&file).unwrap(), config);
        assert!(config.check_new_root(&sub).is_err());
        assert!(config.check_new_root(Path::new("/")).is_err());
    }
}

/// What a client sends to add a folder.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NewRoot {
    pub local_path: PathBuf,
    /// Existing Drive folder; empty creates "gdrive backups/<computer>/<name>".
    pub remote_folder_id: String,
    pub remote_path: String,
    pub mode: SyncMode,
    pub ignore: Vec<String>,
    pub keep_deleted: bool,
}
