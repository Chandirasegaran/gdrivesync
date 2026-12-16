//! Shared types, configuration, ignore rules and small helpers.

pub mod config;
pub mod ignore_rules;
pub mod paths;
pub mod status;

use std::io::Read;
use std::path::Path;

use md5::{Digest, Md5};

/// GTK application ID of the window.
pub const APP_ID: &str = "com.segar.gdrivesync";
/// Well-known D-Bus name owned by the daemon.
pub const DBUS_NAME: &str = "com.segar.gdrivesync.Daemon";
pub const DBUS_PATH: &str = "/com/segar/gdrivesync/Daemon";

/// Per-root private directory (marker file and download temp files). Never synced.
pub const PRIVATE_DIR: &str = ".gdrive-sync";

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn md5_bytes(data: &[u8]) -> String {
    hex(&Md5::digest(data))
}

pub fn md5_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
