//! The real Drive v3 client.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{Method, RequestBuilder, Response, StatusCode, header};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::oauth::TokenSource;
use crate::throttle::Throttle;
use crate::{About, Change, DriveApi, DriveError, ErrorKind, FOLDER_MIME, MetaPatch, RemoteFile, Result, Target};

pub const GOOGLE_BASE: &str = "https://www.googleapis.com";
const FIELDS: &str = "id,name,mimeType,parents,md5Checksum,size,modifiedTime,createdTime,trashed";
/// Must be a multiple of 256 KiB.
const CHUNK: u64 = 8 * 1024 * 1024;
const PIECE: usize = 256 * 1024;
const ATTEMPTS: u32 = 6;
const UNIT: u64 = 256 * 1024;
/// Longest a request may take, or a download may stall.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(900);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiFile {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    mime_type: String,
    #[serde(default)]
    parents: Vec<String>,
    md5_checksum: Option<String>,
    size: Option<String>,
    #[serde(default)]
    modified_time: String,
    #[serde(default)]
    created_time: String,
    #[serde(default)]
    trashed: bool,
}

impl From<ApiFile> for RemoteFile {
    fn from(f: ApiFile) -> Self {
        RemoteFile {
            id: f.id,
            name: f.name,
            mime_type: f.mime_type,
            parent: f.parents.into_iter().next(),
            md5: f.md5_checksum,
            size: f.size.and_then(|s| s.parse().ok()).unwrap_or(0),
            modified: f.modified_time,
            created: f.created_time,
            trashed: f.trashed,
        }
    }
}

pub struct HttpDrive {
    base: String,
    client: reqwest::Client,
    tokens: Arc<TokenSource>,
    pub upload_limit: Arc<Throttle>,
    pub download_limit: Arc<Throttle>,
    retry_base: Duration,
    chunk: u64,
}

fn net(e: reqwest::Error) -> DriveError {
    // `without_url` keeps upload session ids out of the logs.
    DriveError::new(ErrorKind::Transient, format!("network error: {}", e.without_url()))
}

async fn failure(response: Response) -> DriveError {
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    let reason = body["error"]["errors"][0]["reason"].as_str().unwrap_or("");
    let message = body["error"]["message"].as_str().unwrap_or("");
    let kind = match (status.as_u16(), reason) {
        (401, _) => ErrorKind::Auth,
        (403, "storageQuotaExceeded" | "uploadLimitExceeded" | "quotaExceeded") => ErrorKind::Quota,
        (403, "rateLimitExceeded" | "userRateLimitExceeded") => ErrorKind::Transient,
        (408 | 429, _) => ErrorKind::Transient,
        (404 | 410, _) => ErrorKind::NotFound,
        (s, _) if s >= 500 => ErrorKind::Transient,
        _ => ErrorKind::Permanent,
    };
    DriveError::new(kind, format!("Drive returned {status}: {message}"))
}

impl HttpDrive {
    pub fn new(tokens: Arc<TokenSource>) -> Self {
        Self::with_base(GOOGLE_BASE, tokens)
    }

    pub fn with_base(base: &str, tokens: Arc<TokenSource>) -> Self {
        let client = reqwest::Client::builder()
            .user_agent("gdrive-linux-sync")
            .connect_timeout(Duration::from_secs(20))
            // 308 is how an upload session reports progress, so it is not a redirect.
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.status() == StatusCode::PERMANENT_REDIRECT || attempt.previous().len() > 5 {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .expect("HTTP client");
        Self {
            base: base.trim_end_matches('/').into(),
            client,
            tokens,
            upload_limit: Arc::default(),
            download_limit: Arc::default(),
            retry_base: Duration::from_secs(1),
            chunk: CHUNK,
        }
    }

    /// Shorter delays and smaller chunks for tests.
    pub fn tuned(mut self, retry_base: Duration, chunk: u64) -> Self {
        self.retry_base = retry_base;
        self.chunk = chunk;
        self
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn pause(&self, attempt: u32) {
        let jitter = 1.0 + f64::from(uuid::Uuid::new_v4().as_bytes()[0]) / 512.0;
        tokio::time::sleep(self.retry_base.mul_f64(f64::from(1u32 << attempt.min(6)) * jitter)).await;
    }

    async fn authorized(&self, builder: RequestBuilder) -> Result<Response> {
        builder.bearer_auth(self.tokens.access_token().await?).send().await.map_err(net)
    }

    /// Sends an idempotent request, retrying transient failures.
    async fn send(&self, make: impl Fn() -> RequestBuilder + Send) -> Result<Response> {
        let mut refreshed = false;
        let mut attempt = 0;
        loop {
            let mut request = make();
            // Downloads have no overall limit; stalls are caught while reading.
            if !url_is_download(&request) {
                request = request.timeout(REQUEST_TIMEOUT);
            }
            let error = match self.authorized(request).await {
                Ok(r) if r.status().is_success() => return Ok(r),
                Ok(r) => failure(r).await,
                Err(e) => e,
            };
            if error.kind == ErrorKind::Auth && !refreshed {
                refreshed = true;
                self.tokens.invalidate().await;
                continue;
            }
            if error.kind != ErrorKind::Transient || attempt + 1 >= ATTEMPTS {
                return Err(error);
            }
            self.pause(attempt).await;
            attempt += 1;
        }
    }

    async fn json<T: serde::de::DeserializeOwned>(&self, make: impl Fn() -> RequestBuilder + Send) -> Result<T> {
        self.send(make).await?.json().await.map_err(net)
    }

    async fn start_session(&self, target: &Target, size: u64, modified: &str) -> Result<String> {
        let (method, path, metadata) = match target {
            Target::New { parent, name } => (
                Method::POST,
                "/upload/drive/v3/files".to_string(),
                json!({"name": name, "parents": [parent], "modifiedTime": modified}),
            ),
            Target::Existing { id } => (
                Method::PATCH,
                format!("/upload/drive/v3/files/{id}"),
                json!({"modifiedTime": modified}),
            ),
        };
        let url = self.url(&path);
        let response = self
            .send(|| {
                self.client
                    .request(method.clone(), &url)
                    .query(&[("uploadType", "resumable"), ("fields", FIELDS)])
                    .header("X-Upload-Content-Length", size)
                    .json(&metadata)
            })
            .await?;
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(String::from)
            .ok_or_else(|| DriveError::new(ErrorKind::Transient, "no upload session returned"))
    }

    /// The next byte the session expects, from a `308` response.
    fn confirmed(response: &Response) -> u64 {
        response
            .headers()
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('-').next())
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(0, |last| last + 1)
    }

    async fn chunk_body(&self, file: &mut tokio::fs::File, offset: u64, len: u64) -> Result<reqwest::Body> {
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut data = vec![0u8; len as usize];
        file.read_exact(&mut data).await?;
        let limit = self.upload_limit.clone();
        let pieces: Vec<Vec<u8>> = data.chunks(PIECE).map(<[u8]>::to_vec).collect();
        let stream = futures_util::stream::iter(pieces).then(move |piece| {
            let limit = limit.clone();
            async move {
                limit.take(piece.len()).await;
                Ok::<_, std::io::Error>(piece)
            }
        });
        Ok(reqwest::Body::wrap_stream(stream))
    }
}

#[async_trait]
impl DriveApi for HttpDrive {
    async fn about(&self) -> Result<About> {
        let url = self.url("/drive/v3/about");
        let v: Value = self
            .json(|| self.client.get(&url).query(&[("fields", "user(emailAddress),storageQuota(limit,usage)")]))
            .await?;
        let number = |x: &Value| x.as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
        Ok(About {
            email: v["user"]["emailAddress"].as_str().unwrap_or("").into(),
            quota_used: number(&v["storageQuota"]["usage"]),
            quota_limit: number(&v["storageQuota"]["limit"]),
        })
    }

    async fn get(&self, id: &str) -> Result<RemoteFile> {
        let url = self.url(&format!("/drive/v3/files/{id}"));
        let file: ApiFile = self.json(|| self.client.get(&url).query(&[("fields", FIELDS)])).await?;
        Ok(file.into())
    }

    async fn list_children(&self, parent: &str) -> Result<Vec<RemoteFile>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            #[serde(default)]
            files: Vec<ApiFile>,
            next_page_token: Option<String>,
        }
        let url = self.url("/drive/v3/files");
        let q = format!("'{}' in parents and trashed = false", parent.replace('\\', "\\\\").replace('\'', "\\'"));
        let fields = format!("nextPageToken,files({FIELDS})");
        let mut all = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let page: Page = self
                .json(|| {
                    let r = self.client.get(&url).query(&[
                        ("q", q.as_str()),
                        ("fields", fields.as_str()),
                        ("pageSize", "1000"),
                    ]);
                    match &token {
                        Some(t) => r.query(&[("pageToken", t)]),
                        None => r,
                    }
                })
                .await?;
            all.extend(page.files.into_iter().map(RemoteFile::from));
            token = page.next_page_token;
            if token.is_none() {
                return Ok(all);
            }
        }
    }

    async fn start_page_token(&self) -> Result<String> {
        let url = self.url("/drive/v3/changes/startPageToken");
        let v: Value = self.json(|| self.client.get(&url)).await?;
        v["startPageToken"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| DriveError::new(ErrorKind::Transient, "no start page token"))
    }

    async fn changes(&self, token: &str) -> Result<(Vec<Change>, String)> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ApiChange {
            file_id: Option<String>,
            #[serde(default)]
            removed: bool,
            file: Option<ApiFile>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            #[serde(default)]
            changes: Vec<ApiChange>,
            next_page_token: Option<String>,
            new_start_page_token: Option<String>,
        }
        let url = self.url("/drive/v3/changes");
        let fields = format!("nextPageToken,newStartPageToken,changes(fileId,removed,file({FIELDS}))");
        let mut all = Vec::new();
        let mut token = token.to_string();
        loop {
            let page: Page = self
                .json(|| {
                    self.client.get(&url).query(&[
                        ("pageToken", token.as_str()),
                        ("fields", fields.as_str()),
                        ("includeRemoved", "true"),
                        ("spaces", "drive"),
                        ("pageSize", "1000"),
                    ])
                })
                .await?;
            for c in page.changes {
                // Changes to shared drives themselves carry no file id.
                let Some(file_id) = c.file_id else { continue };
                let file = if c.removed { None } else { c.file.map(RemoteFile::from) };
                all.push(Change { file_id, file });
            }
            match (page.next_page_token, page.new_start_page_token) {
                (Some(next), _) => token = next,
                (None, Some(start)) => return Ok((all, start)),
                (None, None) => return Err(DriveError::new(ErrorKind::Transient, "change list had no token")),
            }
        }
    }

    async fn create_folder(&self, parent: &str, name: &str) -> Result<RemoteFile> {
        let url = self.url("/drive/v3/files");
        let body = json!({"name": name, "parents": [parent], "mimeType": FOLDER_MIME});
        // Not idempotent: a lost reply could leave a duplicate, so no blind retry.
        let response = self
            .authorized(self.client.post(&url).query(&[("fields", FIELDS)]).json(&body))
            .await?;
        if !response.status().is_success() {
            return Err(failure(response).await);
        }
        Ok(response.json::<ApiFile>().await.map_err(net)?.into())
    }

    async fn upload(&self, target: &Target, source: &Path) -> Result<RemoteFile> {
        let mut file = tokio::fs::File::open(source).await?;
        let meta = file.metadata().await?;
        let size = meta.len();
        let modified = rfc3339(meta.modified()?);
        let mut session = self.start_session(target, size, &modified).await?;
        let mut offset = 0u64;
        let mut failures = 0u32;
        loop {
            // A throttled chunk must still finish well inside its time limit.
            let rate = self.upload_limit.rate();
            let chunk = if rate == 0 { self.chunk } else { self.chunk.min((rate * 60 / UNIT).max(1) * UNIT) };
            let len = chunk.min(size - offset);
            let range = if size == 0 {
                "bytes */0".to_string()
            } else {
                format!("bytes {offset}-{}/{size}", offset + len - 1)
            };
            let body = self.chunk_body(&mut file, offset, len).await?;
            let request = self
                .client
                .put(&session)
                .header(header::CONTENT_RANGE, range)
                .header(header::CONTENT_LENGTH, len)
                .timeout(CHUNK_TIMEOUT)
                .body(body);
            let error = match self.authorized(request).await {
                Ok(r) if r.status().is_success() => {
                    return Ok(r.json::<ApiFile>().await.map_err(net)?.into());
                }
                Ok(r) if r.status() == StatusCode::PERMANENT_REDIRECT => {
                    let next = Self::confirmed(&r);
                    if next > offset {
                        failures = 0;
                    } else {
                        failures += 1;
                    }
                    offset = next.min(size);
                    if failures < ATTEMPTS {
                        continue;
                    }
                    DriveError::new(ErrorKind::Transient, "upload is not progressing")
                }
                Ok(r) => failure(r).await,
                Err(e) => e,
            };
            failures += 1;
            if failures >= ATTEMPTS || !matches!(error.kind, ErrorKind::Transient | ErrorKind::NotFound | ErrorKind::Auth) {
                return Err(error);
            }
            self.pause(failures - 1).await;
            match error.kind {
                ErrorKind::Auth => self.tokens.invalidate().await,
                ErrorKind::NotFound => {
                    session = self.start_session(target, size, &modified).await?;
                    offset = 0;
                }
                _ => {
                    // Ask the session how much it received.
                    let query = self
                        .client
                        .put(&session)
                        .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                        .header(header::CONTENT_LENGTH, 0)
                        .timeout(REQUEST_TIMEOUT);
                    if let Ok(r) = self.authorized(query).await {
                        if r.status().is_success() {
                            return Ok(r.json::<ApiFile>().await.map_err(net)?.into());
                        }
                        if r.status() == StatusCode::PERMANENT_REDIRECT {
                            offset = Self::confirmed(&r).min(size);
                        }
                    }
                }
            }
        }
    }

    async fn download(&self, id: &str, destination: &Path) -> Result<()> {
        let url = self.url(&format!("/drive/v3/files/{id}"));
        let mut out = tokio::fs::File::create(destination).await?;
        let mut done = 0u64;
        let mut failures = 0u32;
        loop {
            let response = self
                .send(|| {
                    let r = self.client.get(&url).query(&[("alt", "media")]);
                    if done > 0 { r.header(header::RANGE, format!("bytes={done}-")) } else { r }
                })
                .await?;
            if done > 0 && response.status() != StatusCode::PARTIAL_CONTENT {
                out.set_len(0).await?;
                out.seek(std::io::SeekFrom::Start(0)).await?;
                done = 0;
            }
            let mut stream = response.bytes_stream();
            let mut broken = None;
            loop {
                let part = match tokio::time::timeout(REQUEST_TIMEOUT, stream.next()).await {
                    Ok(Some(part)) => part,
                    Ok(None) => break,
                    Err(_) => {
                        broken = Some(DriveError::new(ErrorKind::Transient, "download stalled"));
                        break;
                    }
                };
                match part {
                    Ok(bytes) => {
                        self.download_limit.take(bytes.len()).await;
                        out.write_all(&bytes).await?;
                        done += bytes.len() as u64;
                    }
                    Err(e) => {
                        broken = Some(net(e));
                        break;
                    }
                }
            }
            match broken {
                None => {
                    out.sync_all().await?;
                    return Ok(());
                }
                Some(e) => {
                    failures += 1;
                    if failures >= ATTEMPTS {
                        return Err(e);
                    }
                    self.pause(failures - 1).await;
                }
            }
        }
    }

    async fn update(&self, id: &str, patch: &MetaPatch) -> Result<RemoteFile> {
        let url = self.url(&format!("/drive/v3/files/{id}"));
        let mut body = serde_json::Map::new();
        if let Some(name) = &patch.name {
            body.insert("name".into(), json!(name));
        }
        if let Some(trashed) = patch.trashed {
            body.insert("trashed".into(), json!(trashed));
        }
        let file: ApiFile = self
            .json(|| {
                let mut r = self.client.patch(&url).query(&[("fields", FIELDS)]).json(&body);
                if let Some((new, old)) = &patch.reparent {
                    r = r.query(&[("addParents", new), ("removeParents", old)]);
                }
                r
            })
            .await?;
        Ok(file.into())
    }
}

fn url_is_download(request: &RequestBuilder) -> bool {
    request
        .try_clone()
        .and_then(|r| r.build().ok())
        .is_some_and(|r| r.url().query().is_some_and(|q| q.contains("alt=media")))
}

/// Formats a timestamp as RFC 3339 UTC (civil-from-days, Howard Hinnant).
pub fn rfc3339(time: std::time::SystemTime) -> String {
    let since = time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        since.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        let at = |s| rfc3339(std::time::UNIX_EPOCH + Duration::from_secs(s));
        assert_eq!(at(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(at(951_827_696), "2000-02-29T12:34:56.000Z");
    }
}
