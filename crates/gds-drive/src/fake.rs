//! An in-memory Drive with a change feed, used by tests.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use async_trait::async_trait;
use gds_core::md5_bytes;

use crate::{About, Change, DriveApi, DriveError, ErrorKind, FOLDER_MIME, MetaPatch, RemoteFile, Result, Target};

#[derive(Default)]
struct State {
    files: BTreeMap<String, RemoteFile>,
    content: BTreeMap<String, Vec<u8>>,
    log: Vec<String>,
    next: u64,
    failures: Vec<DriveError>,
    pub uploads: usize,
}

#[derive(Default)]
pub struct FakeDrive(Mutex<State>);

fn missing(id: &str) -> DriveError {
    DriveError::new(ErrorKind::NotFound, format!("no such file {id}"))
}

impl State {
    fn stamp(&mut self) -> String {
        self.next += 1;
        format!("2030-01-01T00:00:00.{:09}Z", self.next)
    }

    fn insert(&mut self, parent: &str, name: &str, mime: &str, data: Option<Vec<u8>>) -> RemoteFile {
        let stamp = self.stamp();
        let id = format!("id{:06}", self.next);
        let file = RemoteFile {
            id: id.clone(),
            name: name.into(),
            mime_type: mime.into(),
            parent: Some(parent.into()),
            md5: data.as_deref().map(md5_bytes),
            size: data.as_ref().map_or(0, |d| d.len() as u64),
            modified: stamp.clone(),
            created: stamp,
            trashed: false,
        };
        if let Some(data) = data {
            self.content.insert(id.clone(), data);
        }
        self.files.insert(id.clone(), file.clone());
        self.log.push(id);
        file
    }

    fn take_failure(&mut self) -> Result<()> {
        match self.failures.pop() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Trashing a folder hides everything below it.
    fn alive(&self, id: &str) -> bool {
        let mut current = id;
        while current != "root" {
            match self.files.get(current) {
                Some(f) if !f.trashed => current = f.parent.as_deref().unwrap_or("root"),
                _ => return false,
            }
        }
        true
    }
}

impl FakeDrive {
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes the next call fail.
    pub fn fail_next(&self, kind: ErrorKind) {
        self.0.lock().unwrap().failures.push(DriveError::new(kind, "injected failure"));
    }

    pub fn upload_count(&self) -> usize {
        self.0.lock().unwrap().uploads
    }

    /// Every live file below the folder `id`, as path -> content (folders end with '/').
    pub fn tree(&self, id: &str) -> BTreeMap<String, String> {
        let state = self.0.lock().unwrap();
        let mut out = BTreeMap::new();
        let mut queue = vec![(id.to_string(), String::new())];
        while let Some((parent, prefix)) = queue.pop() {
            for f in state.files.values() {
                if f.trashed || f.parent.as_deref() != Some(&parent) {
                    continue;
                }
                let path = format!("{prefix}{}", f.name);
                if f.is_folder() {
                    out.insert(format!("{path}/"), String::new());
                    queue.push((f.id.clone(), format!("{path}/")));
                } else {
                    let data = state.content.get(&f.id).map(|d| String::from_utf8_lossy(d).into_owned());
                    out.insert(path, data.unwrap_or_default());
                }
            }
        }
        out
    }

    pub fn find(&self, parent: &str, path: &str) -> Option<RemoteFile> {
        let state = self.0.lock().unwrap();
        let mut current: Option<RemoteFile> = None;
        let mut parent = parent.to_string();
        for part in path.split('/') {
            let f = state
                .files
                .values()
                .find(|f| !f.trashed && f.name == part && f.parent.as_deref() == Some(&parent))?;
            parent = f.id.clone();
            current = Some(f.clone());
        }
        current
    }

    pub fn is_trashed(&self, id: &str) -> bool {
        !self.0.lock().unwrap().alive(id)
    }

    /// Simulates an edit made elsewhere.
    pub fn put(&self, parent: &str, name: &str, data: &str) -> RemoteFile {
        let mut state = self.0.lock().unwrap();
        state.insert(parent, name, "text/plain", Some(data.into()))
    }

    pub fn put_native(&self, parent: &str, name: &str) -> RemoteFile {
        let mut state = self.0.lock().unwrap();
        state.insert(parent, name, "application/vnd.google-apps.document", None)
    }

    pub fn edit(&self, id: &str, data: &str) {
        let mut state = self.0.lock().unwrap();
        let stamp = state.stamp();
        let f = state.files.get_mut(id).expect("file");
        f.md5 = Some(md5_bytes(data.as_bytes()));
        f.size = data.len() as u64;
        f.modified = stamp;
        state.content.insert(id.into(), data.into());
        state.log.push(id.into());
    }
}

#[async_trait]
impl DriveApi for FakeDrive {
    async fn about(&self) -> Result<About> {
        self.0.lock().unwrap().take_failure()?;
        Ok(About { email: "tester@example.com".into(), quota_used: 10, quota_limit: 1000 })
    }

    async fn get(&self, id: &str) -> Result<RemoteFile> {
        let mut state = self.0.lock().unwrap();
        state.take_failure()?;
        let mut file = state.files.get(id).cloned().ok_or_else(|| missing(id))?;
        file.trashed = !state.alive(id);
        Ok(file)
    }

    async fn list_children(&self, parent: &str) -> Result<Vec<RemoteFile>> {
        let mut state = self.0.lock().unwrap();
        state.take_failure()?;
        Ok(state
            .files
            .values()
            .filter(|f| !f.trashed && f.parent.as_deref() == Some(parent))
            .cloned()
            .collect())
    }

    async fn start_page_token(&self) -> Result<String> {
        let mut state = self.0.lock().unwrap();
        state.take_failure()?;
        Ok(state.log.len().to_string())
    }

    async fn changes(&self, token: &str) -> Result<(Vec<Change>, String)> {
        let mut state = self.0.lock().unwrap();
        state.take_failure()?;
        let from: usize = token.parse().unwrap_or(0);
        let changes = state.log[from.min(state.log.len())..]
            .iter()
            .map(|id| Change { file_id: id.clone(), file: state.files.get(id).cloned() })
            .collect();
        Ok((changes, state.log.len().to_string()))
    }

    async fn create_folder(&self, parent: &str, name: &str) -> Result<RemoteFile> {
        let mut state = self.0.lock().unwrap();
        state.take_failure()?;
        Ok(state.insert(parent, name, FOLDER_MIME, None))
    }

    async fn upload(&self, target: &Target, source: &Path) -> Result<RemoteFile> {
        let data = tokio::fs::read(source).await?;
        let mut state = self.0.lock().unwrap();
        state.take_failure()?;
        state.uploads += 1;
        match target {
            Target::New { parent, name } => {
                if state.files.get(parent).is_some_and(|p| !p.is_folder()) {
                    return Err(DriveError::new(ErrorKind::Permanent, "parent is not a folder"));
                }
                Ok(state.insert(parent, name, "text/plain", Some(data)))
            }
            Target::Existing { id } => {
                let stamp = state.stamp();
                let file = state.files.get_mut(id).ok_or_else(|| missing(id))?;
                file.md5 = Some(md5_bytes(&data));
                file.size = data.len() as u64;
                file.modified = stamp;
                let file = file.clone();
                state.content.insert(id.clone(), data);
                state.log.push(id.clone());
                Ok(file)
            }
        }
    }

    async fn download(&self, id: &str, destination: &Path) -> Result<()> {
        let data = {
            let mut state = self.0.lock().unwrap();
            state.take_failure()?;
            state.content.get(id).cloned().ok_or_else(|| missing(id))?
        };
        tokio::fs::write(destination, data).await?;
        Ok(())
    }

    async fn update(&self, id: &str, patch: &MetaPatch) -> Result<RemoteFile> {
        let mut state = self.0.lock().unwrap();
        state.take_failure()?;
        let stamp = state.stamp();
        let file = state.files.get_mut(id).ok_or_else(|| missing(id))?;
        if let Some(name) = &patch.name {
            file.name = name.clone();
        }
        if let Some((new, _)) = &patch.reparent {
            file.parent = Some(new.clone());
        }
        if let Some(trashed) = patch.trashed {
            file.trashed = trashed;
        }
        file.modified = stamp;
        let file = file.clone();
        state.log.push(id.into());
        Ok(file)
    }
}
