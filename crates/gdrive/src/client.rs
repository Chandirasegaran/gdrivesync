//! Runs D-Bus calls on a tokio runtime and hands results back to GTK.

use std::future::Future;
use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use gds_core::config::Config;
use gds_core::status::{Activity, Issue, Status};
use gds_ipc::DaemonProxy;

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

async fn proxy() -> zbus::Result<DaemonProxy<'static>> {
    static BUS: tokio::sync::OnceCell<zbus::Connection> = tokio::sync::OnceCell::const_new();
    let bus = BUS.get_or_try_init(zbus::Connection::session).await?;
    DaemonProxy::new(bus).await
}

/// Calls the daemon; the returned future can be awaited on the GTK main loop.
pub async fn call<T, F, Fut>(make: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(DaemonProxy<'static>) -> Fut + Send + 'static,
    Fut: Future<Output = zbus::Result<T>> + Send + 'static,
{
    runtime()
        .spawn(async move {
            let daemon = proxy().await?;
            make(daemon).await
        })
        .await?
        .map_err(|e| anyhow!(gds_ipc::message(&e)))
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub status: Status,
    pub config: Config,
    pub activity: Vec<Activity>,
    pub issues: Vec<Issue>,
}

pub async fn snapshot() -> Result<Snapshot> {
    let (status, config, activity, issues) = call(|d| async move {
        Ok((d.status().await?, d.get_config().await?, d.activity(100).await?, d.issues().await?))
    })
    .await?;
    Ok(Snapshot {
        status: serde_json::from_str(&status)?,
        config: serde_json::from_str(&config)?,
        activity: serde_json::from_str(&activity)?,
        issues: serde_json::from_str(&issues)?,
    })
}
