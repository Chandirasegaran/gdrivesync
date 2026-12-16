//! Data exchanged between the daemon and its clients.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    SignedOut,
    Idle,
    Syncing,
    Paused,
    Offline,
    Error,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RootStatus {
    pub id: String,
    pub files: usize,
    pub bytes: u64,
    pub last_sync: Option<i64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    pub state: State,
    pub account: Option<String>,
    pub message: String,
    pub pending: usize,
    pub quota_used: u64,
    /// 0 when the account has unlimited storage.
    pub quota_limit: u64,
    pub roots: Vec<RootStatus>,
    /// Items being transferred or changed right now.
    #[serde(default)]
    pub transferring: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Activity {
    pub time: i64,
    pub action: String,
    pub path: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Issue {
    pub id: i64,
    pub root_id: String,
    /// "mass_delete", "conflict" or "error".
    pub kind: String,
    pub path: String,
    pub detail: String,
    pub time: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteFolder {
    pub id: String,
    pub name: String,
}

/// What adding a folder with the given exclusions would upload.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Preview {
    pub files: usize,
    pub folders: usize,
    pub bytes: u64,
    /// A sample of what is left out.
    pub excluded: Vec<String>,
}
