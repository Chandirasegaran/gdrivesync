//! D-Bus client side of the daemon interface. Structured values travel as JSON.

use zbus::proxy;

#[proxy(
    interface = "com.segar.gdrivesync.Daemon1",
    default_service = "com.segar.gdrivesync.Daemon",
    default_path = "/com/segar/gdrivesync/Daemon"
)]
pub trait Daemon {
    /// `gds_core::status::Status`
    fn status(&self) -> zbus::Result<String>;
    /// `gds_core::config::Config`
    fn get_config(&self) -> zbus::Result<String>;
    /// Returns the URL to open in a browser. `client_json` may be empty once set.
    fn sign_in(&self, client_json: &str) -> zbus::Result<String>;
    fn sign_out(&self) -> zbus::Result<()>;
    /// Takes `gds_core::config::NewRoot`, returns the folder id.
    fn add_root(&self, new_root: &str) -> zbus::Result<String>;
    fn update_root(&self, root: &str) -> zbus::Result<()>;
    fn remove_root(&self, id: &str) -> zbus::Result<()>;
    /// Takes a `Config`; its folder list is ignored.
    fn update_settings(&self, config: &str) -> zbus::Result<()>;
    /// 0 minutes pauses until resumed.
    fn pause(&self, minutes: u32) -> zbus::Result<()>;
    fn resume(&self) -> zbus::Result<()>;
    fn sync_now(&self) -> zbus::Result<()>;
    fn activity(&self, limit: u32) -> zbus::Result<String>;
    fn issues(&self) -> zbus::Result<String>;
    fn confirm_deletes(&self, root_id: &str) -> zbus::Result<()>;
    fn dismiss_issue(&self, id: i64) -> zbus::Result<()>;
    /// Folders directly below `parent` ("root" is My Drive).
    fn remote_folders(&self, parent: &str) -> zbus::Result<String>;
    fn preview(&self, new_root: &str) -> zbus::Result<String>;
}

/// The error text without D-Bus type names.
pub fn message(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, detail, _) => match detail {
            Some(d) => d.clone(),
            None => name.to_string(),
        },
        other => other.to_string(),
    }
}
