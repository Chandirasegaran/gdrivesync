//! The real HTTP client against a small local server that mimics Drive,
//! including rate limits, partial uploads and dropped sessions.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use gds_drive::http::HttpDrive;
use gds_drive::oauth::TokenSource;
use gds_drive::{DriveApi, ErrorKind, Target};
use serde_json::json;

#[derive(Default)]
struct Server {
    base: String,
    received: Vec<u8>,
    puts: usize,
    listed: usize,
    range_requests: Vec<String>,
}

type Shared = Arc<Mutex<Server>>;

async fn list(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let mut s = s.lock().unwrap();
    s.listed += 1;
    if s.listed == 1 {
        let body = json!({"error":{"message":"slow down","errors":[{"reason":"userRateLimitExceeded"}]}});
        return (StatusCode::FORBIDDEN, axum::Json(body)).into_response();
    }
    let body = match q.get("pageToken") {
        None => json!({"nextPageToken":"2","files":[{"id":"a","name":"one","size":"3","parents":["p"]}]}),
        Some(_) => json!({"files":[{"id":"b","name":"two","mimeType":"text/plain"}]}),
    };
    axum::Json(body).into_response()
}

async fn start(State(s): State<Shared>) -> Response {
    let location = format!("{}/session", s.lock().unwrap().base);
    ([(header::LOCATION, location)], "").into_response()
}

async fn chunk(State(s): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    let mut s = s.lock().unwrap();
    s.puts += 1;
    let range = headers[header::CONTENT_RANGE].to_str().unwrap().to_string();
    s.range_requests.push(range.clone());
    let total: usize = range.rsplit('/').next().unwrap().parse().unwrap();
    // The second chunk fails: nothing is stored and the client must ask where it is.
    if s.puts == 2 {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    s.received.extend_from_slice(&body);
    if s.received.len() >= total {
        return axum::Json(json!({"id":"up","name":"f","size": total.to_string()})).into_response();
    }
    let have = format!("bytes=0-{}", s.received.len() - 1);
    (StatusCode::PERMANENT_REDIRECT, [(header::RANGE, have)]).into_response()
}

async fn file(Path(id): Path<String>) -> Response {
    if id == "gone" {
        return StatusCode::NOT_FOUND.into_response();
    }
    "downloaded".into_response()
}

async fn serve() -> (HttpDrive, Shared) {
    let shared = Shared::default();
    let app = Router::new()
        .route("/drive/v3/files", get(list))
        .route("/drive/v3/files/{id}", get(file))
        .route("/upload/drive/v3/files", post(start))
        .route("/session", put(chunk))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    shared.lock().unwrap().base = base.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let drive = HttpDrive::with_base(&base, Arc::new(TokenSource::fixed("t")))
        .tuned(Duration::from_millis(5), 1024 * 1024);
    (drive, shared)
}

#[tokio::test]
async fn lists_all_pages_after_a_rate_limit() {
    let (drive, server) = serve().await;
    let files = drive.list_children("p").await.unwrap();
    assert_eq!(files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["one", "two"]);
    assert_eq!(files[0].size, 3);
    assert_eq!(server.lock().unwrap().listed, 3);
}

#[tokio::test]
async fn resumable_upload_survives_a_failed_chunk() {
    let (drive, server) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big");
    let data: Vec<u8> = (0..2_500_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&path, &data).unwrap();
    let target = Target::New { parent: "p".into(), name: "f".into() };
    let uploaded = drive.upload(&target, &path).await.unwrap();
    assert_eq!(uploaded.id, "up");
    let server = server.lock().unwrap();
    assert!(server.received == data, "bytes arrived intact and in order");
    assert!(server.range_requests.contains(&"bytes */2500000".to_string()));
}

#[tokio::test]
async fn downloads_and_classifies_errors() {
    let (drive, _) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out");
    drive.download("x", &path).await.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "downloaded");
    assert_eq!(drive.get("gone").await.unwrap_err().kind, ErrorKind::NotFound);
}
