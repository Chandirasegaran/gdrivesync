//! gdrive background service. `--demo` uses an in-memory Drive.

mod dbus;
mod desktop;
mod service;
mod watch;

use std::sync::Arc;

use anyhow::{Context, Result};
use gds_core::{DBUS_NAME, DBUS_PATH, paths};
use gds_drive::fake::FakeDrive;
use gds_drive::secrets::{KeyringStore, MemoryStore, SecretStore};

use crate::service::{HttpOrFake, Service};

#[tokio::main]
async fn main() -> Result<()> {
    let mut demo = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--demo" => demo = true,
            "--version" => {
                println!("gdrived {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other => anyhow::bail!("unknown option {other} (options: --demo, --version)"),
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .without_time()
        .init();

    let service = if demo {
        let dir = paths::data_dir().join("demo");
        let secrets: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());
        // The in-memory Drive is empty on every start, so the old state is too.
        let _ = std::fs::remove_dir_all(&dir);
        let service = Service::new(dir.join("config.toml"), &dir.join("state.db"), secrets, true)?;
        *service.drive.write().unwrap() = Some(Arc::new(HttpOrFake::fake(Arc::new(FakeDrive::new()))));
        Arc::new(service)
    } else {
        let service = Service::new(paths::config_file(), &paths::state_db(), Arc::new(KeyringStore), false)?;
        Arc::new(service)
    };

    // Owning the name also guarantees a single running daemon.
    let _bus = zbus::connection::Builder::session()?
        .serve_at(DBUS_PATH, dbus::Daemon(service.clone()))?
        .name(DBUS_NAME)?
        .build()
        .await
        .context("cannot use the session bus (is gdrived already running?)")?;

    if let Err(e) = service.restore_session().await {
        tracing::warn!("cannot restore the sign-in yet: {e:#}");
        service.restore_retries.store(10, std::sync::atomic::Ordering::Relaxed);
    }
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    tokio::select! {
        _ = service.clone().run() => {}
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    Ok(())
}
