//! The long-running sync loop and the state the D-Bus interface works on.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use gds_core::config::{Config, NewRoot, RootConfig};
use gds_core::ignore_rules::IgnoreRules;
use gds_core::now_secs;
use gds_core::status::{Preview, RootStatus, State, Status};
use gds_drive::http::HttpDrive;
use gds_drive::oauth::{self, Client, SignIn, TokenSource};
use gds_drive::secrets::SecretStore;
use gds_drive::{DriveApi, DriveError, ErrorKind, ensure_folder_path};
use gds_engine::db::Db;
use gds_engine::{Active, Engine, Trash};
use tokio::sync::{Notify, mpsc};

use crate::desktop;
use crate::watch::FolderWatcher;

/// Files must be quiet this long before they are uploaded.
const SETTLE: Duration = Duration::from_secs(2);
const DEBOUNCE: Duration = Duration::from_millis(1500);

pub struct Service {
    pub config_path: PathBuf,
    pub config: RwLock<Config>,
    pub db: Arc<Db>,
    pub secrets: Arc<dyn SecretStore>,
    pub drive: RwLock<Option<Arc<HttpOrFake>>>,
    pub status: Mutex<Status>,
    pub wake: Notify,
    pub stop_pass: Arc<AtomicBool>,
    confirmed: Mutex<HashSet<String>>,
    active: Active,
    /// Attempts left to read a keyring that was not ready at start-up.
    pub restore_retries: AtomicU32,
    /// In-memory Drive for trying the app out.
    pub demo: bool,
}

/// The active Drive connection.
pub struct HttpOrFake {
    pub api: Arc<dyn DriveApi>,
    http: Option<Arc<HttpDrive>>,
}

impl HttpOrFake {
    pub fn fake(api: Arc<dyn DriveApi>) -> Self {
        Self { api, http: None }
    }
}

struct Shared(Arc<HttpDrive>);

#[async_trait::async_trait]
impl DriveApi for Shared {
    async fn about(&self) -> gds_drive::Result<gds_drive::About> {
        self.0.about().await
    }
    async fn get(&self, id: &str) -> gds_drive::Result<gds_drive::RemoteFile> {
        self.0.get(id).await
    }
    async fn list_children(&self, parent: &str) -> gds_drive::Result<Vec<gds_drive::RemoteFile>> {
        self.0.list_children(parent).await
    }
    async fn start_page_token(&self) -> gds_drive::Result<String> {
        self.0.start_page_token().await
    }
    async fn changes(&self, token: &str) -> gds_drive::Result<(Vec<gds_drive::Change>, String)> {
        self.0.changes(token).await
    }
    async fn create_folder(&self, parent: &str, name: &str) -> gds_drive::Result<gds_drive::RemoteFile> {
        self.0.create_folder(parent, name).await
    }
    async fn upload(&self, target: &gds_drive::Target, source: &Path) -> gds_drive::Result<gds_drive::RemoteFile> {
        self.0.upload(target, source).await
    }
    async fn download(&self, id: &str, destination: &Path) -> gds_drive::Result<()> {
        self.0.download(id, destination).await
    }
    async fn update(&self, id: &str, patch: &gds_drive::MetaPatch) -> gds_drive::Result<gds_drive::RemoteFile> {
        self.0.update(id, patch).await
    }
}

fn hostname() -> String {
    let name = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let name = name.trim();
    if name.is_empty() { "computer".into() } else { name.into() }
}

impl Service {
    pub fn new(config_path: PathBuf, db_path: &Path, secrets: Arc<dyn SecretStore>, demo: bool) -> Result<Self> {
        Ok(Self {
            config: RwLock::new(Config::load(&config_path)?),
            config_path,
            db: Arc::new(Db::open(db_path)?),
            secrets,
            drive: RwLock::new(None),
            status: Mutex::default(),
            wake: Notify::new(),
            stop_pass: Arc::default(),
            confirmed: Mutex::default(),
            active: Active::default(),
            restore_retries: AtomicU32::new(0),
            demo,
        })
    }

    pub fn config(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    /// Changes, saves and applies the configuration.
    pub fn edit_config<T>(&self, change: impl FnOnce(&mut Config) -> Result<T>) -> Result<T> {
        let mut guard = self.config.write().unwrap();
        let mut next = guard.clone();
        let out = change(&mut next)?;
        next.save(&self.config_path)?;
        *guard = next;
        drop(guard);
        self.interrupt();
        Ok(out)
    }

    /// Restarts the current pass with fresh settings.
    pub fn interrupt(&self) {
        self.stop_pass.store(true, Ordering::Relaxed);
        self.wake.notify_one();
    }

    pub fn confirm_deletes(&self, root: &str) {
        self.confirmed.lock().unwrap().insert(root.into());
        self.wake.notify_one();
    }

    pub fn api(&self) -> Result<Arc<dyn DriveApi>> {
        let drive = self.drive.read().unwrap();
        Ok(drive.as_ref().context("not signed in")?.api.clone())
    }

    /// Restores the session saved in the keyring, if any.
    pub async fn restore_session(&self) -> Result<()> {
        let id = self.config().client_id;
        if id.is_empty() {
            return Ok(());
        }
        let secret = self.secrets.get(oauth::SECRET_KEY).await?;
        let token = self.secrets.get(oauth::REFRESH_KEY).await?;
        if let (Some(secret), Some(token)) = (secret, token) {
            self.connect(Client { id, secret }, token);
        }
        Ok(())
    }

    fn connect(&self, client: Client, refresh_token: String) {
        let tokens = TokenSource::new(client, refresh_token, Some(self.secrets.clone()));
        let http = Arc::new(HttpDrive::new(Arc::new(tokens)));
        *self.drive.write().unwrap() = Some(Arc::new(HttpOrFake {
            api: Arc::new(Shared(http.clone())),
            http: Some(http),
        }));
    }

    /// Starts sign-in and finishes it in the background. Returns the URL.
    pub async fn sign_in(self: &Arc<Self>, client_json: &str) -> Result<String> {
        if self.demo {
            bail!("the demo is already signed in");
        }
        let client = if client_json.trim().is_empty() {
            // The client used before, else the one that comes with the app.
            let id = self.config().client_id;
            let secret = if id.is_empty() { None } else { self.secrets.get(oauth::SECRET_KEY).await? };
            match secret {
                Some(secret) => Client { id, secret },
                None => oauth::default_client().context(oauth::NO_CLIENT)?,
            }
        } else {
            oauth::parse_client_json(client_json)?
        };
        // Fails now rather than after the browser round trip if there is no keyring.
        self.secrets.set(oauth::SECRET_KEY, &client.secret).await?;
        let flow = SignIn::start(client.clone()).await?;
        let url = flow.url.clone();
        let service = self.clone();
        tokio::spawn(async move {
            let result = async {
                let token = flow.finish().await?;
                service.secrets.set(oauth::REFRESH_KEY, &token).await?;
                service.edit_config(|c| {
                    c.client_id = client.id.clone();
                    Ok(())
                })?;
                service.connect(client, token);
                let email = service.api()?.about().await?.email;
                // Another account's folder ids would be meaningless.
                if service.db.get("account")?.is_some_and(|old| old != email) {
                    service.db.reset()?;
                    service.edit_config(|c| {
                        c.roots.clear();
                        Ok(())
                    })?;
                }
                service.db.set("account", &email)?;
                anyhow::Ok(())
            }
            .await;
            match result {
                Ok(()) => desktop::notify("Signed in to Google Drive", "Choose the folders to sync.").await,
                Err(e) => {
                    tracing::warn!("sign-in failed: {e:#}");
                    desktop::notify("Sign-in failed", &format!("{e:#}")).await;
                }
            }
            service.interrupt();
        });
        Ok(url)
    }

    pub async fn sign_out(&self) -> Result<()> {
        *self.drive.write().unwrap() = None;
        self.secrets.delete(oauth::REFRESH_KEY).await?;
        self.interrupt();
        Ok(())
    }

    fn draft_root(&self, new: &NewRoot) -> Result<RootConfig> {
        let path = self.config().check_new_root(&new.local_path)?;
        Ok(RootConfig {
            local_path: path,
            mode: new.mode,
            ignore: new.ignore.clone(),
            propagate_deletes: !new.keep_deleted,
            ..Default::default()
        })
    }

    pub async fn add_root(&self, new: NewRoot) -> Result<String> {
        let api = self.api()?;
        let mut root = self.draft_root(&new)?;
        let used: Vec<String> = self.config().roots.iter().map(|r| r.remote_folder_id.clone()).collect();
        if new.remote_folder_id.is_empty() {
            let name = root.local_path.file_name().context("folder has no name")?.to_string_lossy().into_owned();
            let host = hostname();
            let mut n = 1;
            loop {
                let folder = if n == 1 { name.clone() } else { format!("{name} {n}") };
                let id = ensure_folder_path(api.as_ref(), &["gdrive backups", &host, &folder]).await?;
                if !used.contains(&id) {
                    root.remote_folder_id = id;
                    root.remote_path = format!("My Drive/gdrive backups/{host}/{folder}");
                    break;
                }
                n += 1;
            }
        } else {
            if new.remote_folder_id == "root" {
                bail!("choose a folder inside My Drive rather than all of it");
            }
            if used.contains(&new.remote_folder_id) {
                bail!("that Drive folder is already synced");
            }
            let folder = api.get(&new.remote_folder_id).await?;
            if !folder.is_folder() || folder.trashed {
                bail!("that is not a Drive folder");
            }
            root.remote_folder_id = folder.id;
            root.remote_path = if new.remote_path.is_empty() { folder.name } else { new.remote_path };
        }
        let id = root.id.clone();
        self.edit_config(|c| {
            c.check_new_root(&root.local_path)?;
            c.roots.push(root);
            Ok(())
        })?;
        Ok(id)
    }

    pub fn update_root(&self, root: RootConfig) -> Result<()> {
        self.edit_config(|c| {
            let slot = c.roots.iter_mut().find(|r| r.id == root.id).context("no such folder")?;
            // Where it syncs to is fixed; remove and add the folder to change it.
            let (local_path, remote_folder_id) = (slot.local_path.clone(), slot.remote_folder_id.clone());
            *slot = root;
            slot.local_path = local_path;
            slot.remote_folder_id = remote_folder_id;
            Ok(())
        })
    }

    /// Stops syncing a folder. Files stay where they are on both sides.
    pub fn remove_root(&self, id: &str) -> Result<()> {
        let root = self.edit_config(|c| {
            let index = c.roots.iter().position(|r| r.id == id).context("no such folder")?;
            Ok(c.roots.remove(index))
        })?;
        self.db.forget_root(id)?;
        let _ = std::fs::remove_dir_all(root.local_path.join(gds_core::PRIVATE_DIR));
        Ok(())
    }

    pub fn preview(&self, new: NewRoot) -> Result<Preview> {
        let root = self.draft_root(&new)?;
        let rules = IgnoreRules::new(&self.config(), &root);
        let mut out = Preview::default();
        let mut stack = vec![root.local_path.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                let path = entry.path();
                let Ok(rel) = path.strip_prefix(&root.local_path) else { continue };
                if rules.is_ignored(rel, meta.is_dir()) {
                    if out.excluded.len() < 50 {
                        out.excluded.push(rel.display().to_string());
                    }
                } else if meta.is_dir() {
                    out.folders += 1;
                    stack.push(path);
                } else if meta.is_file() {
                    out.files += 1;
                    out.bytes += meta.len();
                }
            }
        }
        Ok(out)
    }

    pub fn status(&self) -> Status {
        let mut status = self.status.lock().unwrap().clone();
        status.transferring = self.active.lock().unwrap().iter().take(20).cloned().collect();
        if !status.transferring.is_empty() && !matches!(status.state, State::SignedOut | State::Paused) {
            status.state = State::Syncing;
            status.message = "Syncing files".into();
        }
        status
    }

    fn set_state(&self, state: State, message: impl Into<String>) {
        let mut status = self.status.lock().unwrap();
        status.state = state;
        status.message = message.into();
    }

    /// The main loop.
    pub async fn run(self: Arc<Self>) {
        let (events_tx, mut events) = mpsc::unbounded_channel();
        let mut watcher = FolderWatcher::new(events_tx.clone());
        let mut known_issues: HashSet<i64> = self.db.issues().unwrap_or_default().iter().map(|i| i.id).collect();
        let mut roots: HashMap<String, RootStatus> = HashMap::new();
        let mut quota_checked = 0;
        let mut wait = Duration::ZERO;
        loop {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = self.wake.notified() => {}
                Some(()) = events.recv() => {
                    // Let a burst of changes finish.
                    while let Ok(Some(())) = tokio::time::timeout(DEBOUNCE, events.recv()).await {}
                }
            }
            self.stop_pass.store(false, Ordering::Relaxed);
            let config = self.config();
            wait = Duration::from_secs(config.poll_seconds.clamp(5, 3600));

            let left = self.restore_retries.load(Ordering::Relaxed);
            if left > 0 && self.drive.read().unwrap().is_none() {
                match self.restore_session().await {
                    Ok(()) => self.restore_retries.store(0, Ordering::Relaxed),
                    Err(e) => {
                        tracing::warn!("cannot restore the sign-in: {e:#}");
                        self.restore_retries.store(left - 1, Ordering::Relaxed);
                    }
                }
            }

            let Some(drive) = self.drive.read().unwrap().clone() else {
                let mut status = self.status.lock().unwrap();
                *status = Status { message: "Not signed in".into(), ..Default::default() };
                continue;
            };
            if config.paused && config.paused_until.is_none_or(|t| t > now_secs()) {
                self.set_state(State::Paused, "Paused");
                if let Some(until) = config.paused_until {
                    wait = Duration::from_secs((until - now_secs()).max(1) as u64);
                }
                continue;
            }
            if config.pause_on_metered && !self.demo && desktop::network_is_metered().await {
                self.set_state(State::Paused, "Waiting: the network is metered");
                continue;
            }
            if let Some(http) = &drive.http {
                http.upload_limit.set_kib_per_sec(config.upload_kib_per_sec);
                http.download_limit.set_kib_per_sec(config.download_kib_per_sec);
            }

            let engine = Engine {
                db: self.db.clone(),
                drive: drive.api.clone(),
                trash: Trash::Desktop,
                settle: SETTLE,
                stop: self.stop_pass.clone(),
                active: self.active.clone(),
            };
            if self.status.lock().unwrap().state != State::Idle {
                self.set_state(State::Syncing, "Checking for changes");
            }
            let outcome: Result<(usize, bool, bool)> = async {
                if now_secs() - quota_checked >= 300 {
                    let about = drive.api.about().await?;
                    let mut status = self.status.lock().unwrap();
                    status.account = Some(about.email.clone());
                    status.quota_used = about.quota_used;
                    status.quota_limit = about.quota_limit;
                    drop(status);
                    self.db.set("account", &about.email)?;
                    quota_checked = now_secs();
                }
                engine.refresh_remote(&config).await?;
                let (mut changed, mut again, mut failed) = (0, false, false);
                for root in &config.roots {
                    if root.paused || self.stop_pass.load(Ordering::Relaxed) {
                        continue;
                    }
                    let confirm = self.confirmed.lock().unwrap().remove(&root.id);
                    let mut on_dir = |dir: &Path| watcher.add(dir);
                    let status = roots.entry(root.id.clone()).or_default();
                    status.id = root.id.clone();
                    match engine.sync_root(&config, root, confirm, &mut on_dir).await {
                        Ok(report) => {
                            changed += report.changed;
                            again |= report.again;
                            status.files = report.files;
                            status.bytes = report.bytes;
                            status.last_sync = Some(now_secs());
                            status.error = None;
                        }
                        Err(e) if e.downcast_ref::<DriveError>().is_some_and(|d| d.kind != ErrorKind::NotFound) => {
                            return Err(e);
                        }
                        Err(e) => {
                            failed = true;
                            status.error = Some(format!("{e:#}"));
                            self.db.raise_issue(&root.id, "error", "", &format!("{e:#}"))?;
                        }
                    }
                    if status.error.is_none() {
                        self.db.clear_issue(&root.id, "error", "")?;
                    }
                }
                Ok((changed, again, failed))
            }
            .await;
            if !self.stop_pass.load(Ordering::Relaxed) {
                watcher.prune();
            }
            roots.retain(|id, _| config.root(id).is_some());
            self.status.lock().unwrap().roots = config.roots.iter().filter_map(|r| roots.get(&r.id).cloned()).collect();

            match outcome {
                Ok((changed, again, failed)) => {
                    let issues = self.db.issues().unwrap_or_default();
                    self.status.lock().unwrap().pending = issues.len();
                    let fresh: Vec<_> = issues.iter().filter(|i| !known_issues.contains(&i.id)).collect();
                    if let Some(first) = fresh.first() {
                        let title = if fresh.len() == 1 { "gdrive needs attention".to_string() } else { format!("{} new sync issues", fresh.len()) };
                        desktop::notify(&title, &format!("{} {}", first.path, first.detail)).await;
                    }
                    known_issues = issues.iter().map(|i| i.id).collect();
                    let message = if failed {
                        "Some folders could not be synced"
                    } else if watcher.limit_hit {
                        "Up to date (too many folders to watch them all; checking periodically)"
                    } else {
                        "Up to date"
                    };
                    self.set_state(if failed { State::Error } else { State::Idle }, message);
                    if again {
                        wait = SETTLE;
                    } else if changed > 0 {
                        wait = wait.min(Duration::from_secs(10));
                    }
                }
                Err(e) => match e.downcast_ref::<DriveError>().map(|d| d.kind) {
                    Some(ErrorKind::Auth) => {
                        *self.drive.write().unwrap() = None;
                        self.set_state(State::SignedOut, "Please sign in again");
                        desktop::notify("Sign in again", "gdrive lost access to your Google Drive.").await;
                    }
                    Some(ErrorKind::Transient) => self.set_state(State::Offline, format!("{e}")),
                    Some(ErrorKind::Quota) => {
                        self.set_state(State::Error, "Google Drive is full or the daily upload limit was reached");
                        desktop::notify("Uploads stopped", &format!("{e}")).await;
                        wait = Duration::from_secs(3600);
                    }
                    Some(ErrorKind::NotFound) => {
                        // Usually an expired change cursor: start over.
                        let _ = self.db.set("cursor", "");
                        self.set_state(State::Error, format!("{e}"));
                    }
                    _ => {
                        tracing::error!("sync failed: {e:#}");
                        self.set_state(State::Error, format!("{e:#}"));
                    }
                },
            }
        }
    }
}

