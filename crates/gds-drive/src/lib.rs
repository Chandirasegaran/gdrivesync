//! Google Drive v3 access: the `DriveApi` trait, the real HTTP client, OAuth,
//! token storage and an in-memory fake for tests.

pub mod fake;
pub mod http;
pub mod oauth;
pub mod secrets;
pub mod throttle;

use std::path::Path;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
pub const NATIVE_PREFIX: &str = "application/vnd.google-apps.";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFile {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub parent: Option<String>,
    pub md5: Option<String>,
    pub size: u64,
    /// RFC 3339, as Drive sends it.
    pub modified: String,
    pub created: String,
    pub trashed: bool,
}

impl RemoteFile {
    pub fn is_folder(&self) -> bool {
        self.mime_type == FOLDER_MIME
    }

    /// Google Docs, Sheets, shortcuts and the like: no bytes to download.
    pub fn is_native(&self) -> bool {
        !self.is_folder() && self.mime_type.starts_with(NATIVE_PREFIX)
    }
}

#[derive(Debug, Clone)]
pub struct Change {
    pub file_id: String,
    /// `None` when the item was removed or access was lost.
    pub file: Option<RemoteFile>,
}

#[derive(Debug, Clone, Default)]
pub struct About {
    pub email: String,
    pub quota_used: u64,
    pub quota_limit: u64,
}

#[derive(Debug, Clone, Default)]
pub struct MetaPatch {
    pub name: Option<String>,
    /// (new parent, old parent)
    pub reparent: Option<(String, String)>,
    pub trashed: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Worth retrying: network, 5xx, rate limit.
    Transient,
    /// Sign-in is required.
    Auth,
    Quota,
    NotFound,
    Permanent,
}

#[derive(Debug, Clone)]
pub struct DriveError {
    pub kind: ErrorKind,
    pub message: String,
}

impl DriveError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
}

impl std::fmt::Display for DriveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DriveError {}

impl From<std::io::Error> for DriveError {
    fn from(e: std::io::Error) -> Self {
        Self::new(ErrorKind::Permanent, format!("local file error: {e}"))
    }
}

pub type Result<T> = std::result::Result<T, DriveError>;

/// Where an upload goes.
#[derive(Debug, Clone)]
pub enum Target {
    New { parent: String, name: String },
    Existing { id: String },
}

#[async_trait]
pub trait DriveApi: Send + Sync {
    async fn about(&self) -> Result<About>;
    async fn get(&self, id: &str) -> Result<RemoteFile>;
    /// All non-trashed children, every page.
    async fn list_children(&self, parent: &str) -> Result<Vec<RemoteFile>>;
    async fn start_page_token(&self) -> Result<String>;
    /// All changes since `token`, and the token to use next time.
    async fn changes(&self, token: &str) -> Result<(Vec<Change>, String)>;
    async fn create_folder(&self, parent: &str, name: &str) -> Result<RemoteFile>;
    async fn upload(&self, target: &Target, source: &Path) -> Result<RemoteFile>;
    async fn download(&self, id: &str, destination: &Path) -> Result<()>;
    async fn update(&self, id: &str, patch: &MetaPatch) -> Result<RemoteFile>;
}

/// Returns the id of the folder at `path` below My Drive, creating what is missing.
pub async fn ensure_folder_path(api: &dyn DriveApi, path: &[&str]) -> Result<String> {
    let mut parent = "root".to_string();
    for name in path {
        let found = api
            .list_children(&parent)
            .await?
            .into_iter()
            .filter(|f| f.is_folder() && f.name == *name)
            .min_by(|a, b| a.created.cmp(&b.created));
        parent = match found {
            Some(f) => f.id,
            None => api.create_folder(&parent, name).await?.id,
        };
    }
    Ok(parent)
}
