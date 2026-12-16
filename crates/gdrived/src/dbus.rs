//! The D-Bus interface. See `gds_ipc::Daemon` for the client side.

use std::sync::Arc;

use gds_core::config::{Config, NewRoot, RootConfig};
use gds_core::now_secs;
use gds_core::status::RemoteFolder;
use zbus::fdo::{Error, Result};

use crate::service::Service;

pub struct Daemon(pub Arc<Service>);

fn fail(e: impl std::fmt::Display) -> Error {
    Error::Failed(format!("{e:#}"))
}

fn json<T: serde::Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(fail)
}

fn parse<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    serde_json::from_str(text).map_err(fail)
}

#[zbus::interface(name = "com.segar.gdrivesync.Daemon1")]
impl Daemon {
    fn status(&self) -> Result<String> {
        json(&self.0.status())
    }

    fn get_config(&self) -> Result<String> {
        json(&self.0.config())
    }

    async fn sign_in(&self, client_json: String) -> Result<String> {
        self.0.sign_in(&client_json).await.map_err(fail)
    }

    async fn sign_out(&self) -> Result<()> {
        self.0.sign_out().await.map_err(fail)
    }

    async fn add_root(&self, new_root: String) -> Result<String> {
        self.0.add_root(parse::<NewRoot>(&new_root)?).await.map_err(fail)
    }

    fn update_root(&self, root: String) -> Result<()> {
        self.0.update_root(parse::<RootConfig>(&root)?).map_err(fail)
    }

    fn remove_root(&self, id: String) -> Result<()> {
        self.0.remove_root(&id).map_err(fail)
    }

    fn update_settings(&self, config: String) -> Result<()> {
        let new: Config = parse(&config)?;
        self.0
            .edit_config(|c| {
                c.global_ignore = new.global_ignore;
                c.upload_kib_per_sec = new.upload_kib_per_sec;
                c.download_kib_per_sec = new.download_kib_per_sec;
                c.poll_seconds = new.poll_seconds;
                c.mass_delete_limit = new.mass_delete_limit;
                c.pause_on_metered = new.pause_on_metered;
                Ok(())
            })
            .map_err(fail)
    }

    fn pause(&self, minutes: u32) -> Result<()> {
        self.0
            .edit_config(|c| {
                c.paused = true;
                c.paused_until = (minutes > 0).then(|| now_secs() + i64::from(minutes) * 60);
                Ok(())
            })
            .map_err(fail)
    }

    fn resume(&self) -> Result<()> {
        self.0
            .edit_config(|c| {
                c.paused = false;
                c.paused_until = None;
                Ok(())
            })
            .map_err(fail)
    }

    fn sync_now(&self) {
        self.0.wake.notify_one();
    }

    fn activity(&self, limit: u32) -> Result<String> {
        json(&self.0.db.activity(limit.min(5000) as usize).map_err(fail)?)
    }

    fn issues(&self) -> Result<String> {
        json(&self.0.db.issues().map_err(fail)?)
    }

    fn confirm_deletes(&self, root_id: String) {
        self.0.confirm_deletes(&root_id);
    }

    fn dismiss_issue(&self, id: i64) -> Result<()> {
        self.0.db.dismiss_issue(id).map_err(fail)?;
        self.0.wake.notify_one();
        Ok(())
    }

    async fn remote_folders(&self, parent: String) -> Result<String> {
        let mut folders: Vec<RemoteFolder> = self
            .0
            .api()
            .map_err(fail)?
            .list_children(&parent)
            .await
            .map_err(fail)?
            .into_iter()
            .filter(|f| f.is_folder())
            .map(|f| RemoteFolder { id: f.id, name: f.name })
            .collect();
        folders.sort_by_key(|f| f.name.to_lowercase());
        json(&folders)
    }

    async fn preview(&self, new_root: String) -> Result<String> {
        let new: NewRoot = parse(&new_root)?;
        let service = self.0.clone();
        let preview = tokio::task::spawn_blocking(move || service.preview(new))
            .await
            .map_err(fail)?
            .map_err(fail)?;
        json(&preview)
    }
}
