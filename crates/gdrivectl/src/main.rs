//! Command line control of the gdrive daemon.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use gds_core::config::{Config, NewRoot, SyncMode};
use gds_core::status::{Activity, Issue, Preview, RemoteFolder, Status};
use gds_ipc::DaemonProxy;

#[derive(Parser)]
#[command(name = "gdrivectl", version, about = "Control gdrive sync")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show what the daemon is doing
    Status,
    /// Sign in with Google (opens a URL); a client JSON is needed only once
    Login { client_json: Option<PathBuf> },
    Logout,
    /// List synced folders
    Folders,
    /// Back up a folder (or sync it both ways)
    Add {
        path: PathBuf,
        /// Sync changes in both directions
        #[arg(long)]
        two_way: bool,
        /// gitignore-style pattern to leave out (repeatable)
        #[arg(long = "ignore", short)]
        ignore: Vec<String>,
        /// Existing Drive folder id (see `drive-folders`)
        #[arg(long, default_value = "")]
        remote_id: String,
        /// Keep files on Drive when they are deleted here
        #[arg(long)]
        keep_deleted: bool,
        /// Only show what would be uploaded
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop syncing a folder (no files are deleted)
    Remove { id: String },
    /// List folders on Drive
    DriveFolders {
        #[arg(default_value = "root")]
        parent: String,
    },
    /// Pause, optionally for some minutes
    Pause { minutes: Option<u32> },
    Resume,
    /// Sync now
    Sync,
    /// Recent activity
    Log {
        #[arg(default_value_t = 30)]
        limit: u32,
    },
    /// Conflicts and errors
    Issues,
    /// Allow a held mass deletion
    ConfirmDeletes { folder_id: String },
    Dismiss { issue_id: i64 },
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if value < 1024.0 {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.0;
    }
    format!("{value:.1} TiB")
}

async fn config(daemon: &DaemonProxy<'_>) -> Result<Config> {
    Ok(serde_json::from_str(&daemon.get_config().await?)?)
}

async fn run(command: Command) -> Result<()> {
    let bus = zbus::Connection::session().await?;
    let daemon = DaemonProxy::new(&bus).await?;
    match command {
        Command::Status => {
            let s: Status = serde_json::from_str(&daemon.status().await?)?;
            println!("{:?}: {}", s.state, s.message);
            if let Some(account) = &s.account {
                let limit = if s.quota_limit == 0 { "unlimited".into() } else { size(s.quota_limit) };
                println!("Account: {account} ({} of {limit} used)", size(s.quota_used));
            }
            let config = config(&daemon).await?;
            for r in &s.roots {
                let path = config.root(&r.id).map(|c| c.local_path.display().to_string()).unwrap_or_default();
                println!("  {path}: {} files, {}", r.files, size(r.bytes));
                if let Some(e) = &r.error {
                    println!("    error: {e}");
                }
            }
            if s.pending > 0 {
                println!("{} issue(s): run `gdrivectl issues`", s.pending);
            }
        }
        Command::Login { client_json } => {
            let json = match client_json {
                Some(path) => std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?,
                None => String::new(),
            };
            let url = daemon.sign_in(&json).await?;
            println!("Open this address in your browser to finish signing in:\n\n{url}");
            let _ = std::process::Command::new("xdg-open").arg(&url).status();
        }
        Command::Logout => daemon.sign_out().await?,
        Command::Folders => {
            for r in config(&daemon).await?.roots {
                let mode = if r.mode == SyncMode::Backup { "backup" } else { "two-way" };
                println!("{}  [{mode}]  {} -> {}", r.id, r.local_path.display(), r.remote_path);
            }
        }
        Command::Add { path, two_way, ignore, remote_id, keep_deleted, dry_run } => {
            let new = NewRoot {
                local_path: std::path::absolute(path)?,
                remote_folder_id: remote_id,
                remote_path: String::new(),
                mode: if two_way { SyncMode::TwoWay } else { SyncMode::Backup },
                ignore,
                keep_deleted,
            };
            let json = serde_json::to_string(&new)?;
            if dry_run {
                let p: Preview = serde_json::from_str(&daemon.preview(&json).await?)?;
                println!("{} files in {} folders, {}", p.files, p.folders, size(p.bytes));
                for e in p.excluded {
                    println!("  excluded: {e}");
                }
            } else {
                println!("Added {}", daemon.add_root(&json).await?);
            }
        }
        Command::Remove { id } => daemon.remove_root(&id).await?,
        Command::DriveFolders { parent } => {
            let folders: Vec<RemoteFolder> = serde_json::from_str(&daemon.remote_folders(&parent).await?)?;
            for f in folders {
                println!("{}  {}", f.id, f.name);
            }
        }
        Command::Pause { minutes } => daemon.pause(minutes.unwrap_or(0)).await?,
        Command::Resume => daemon.resume().await?,
        Command::Sync => daemon.sync_now().await?,
        Command::Log { limit } => {
            let log: Vec<Activity> = serde_json::from_str(&daemon.activity(limit).await?)?;
            for a in log.iter().rev() {
                println!("{:>7}s ago  {}  {}", gds_core::now_secs() - a.time, a.action, a.path);
            }
        }
        Command::Issues => {
            let issues: Vec<Issue> = serde_json::from_str(&daemon.issues().await?)?;
            for i in issues {
                println!("#{} [{}] folder {} {}: {}", i.id, i.kind, i.root_id, i.path, i.detail);
            }
        }
        Command::ConfirmDeletes { folder_id } => daemon.confirm_deletes(&folder_id).await?,
        Command::Dismiss { issue_id } => daemon.dismiss_issue(issue_id).await?,
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(e) = run(Cli::parse().command).await {
        match e.downcast_ref::<zbus::Error>() {
            Some(z) => eprintln!("error: {}", gds_ipc::message(z)),
            None => eprintln!("error: {e:#}"),
        }
        std::process::exit(1);
    }
}
