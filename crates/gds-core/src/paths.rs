//! XDG locations. Every path honours the XDG_* overrides, which the tests rely on.

use std::path::PathBuf;

fn base(var: &str, fallback: &str) -> PathBuf {
    match std::env::var_os(var) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(fallback),
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn config_dir() -> PathBuf {
    base("XDG_CONFIG_HOME", ".config").join("gdrive-sync")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn data_dir() -> PathBuf {
    base("XDG_DATA_HOME", ".local/share").join("gdrive-sync")
}

pub fn state_db() -> PathBuf {
    data_dir().join("state.db")
}

pub fn autostart_file() -> PathBuf {
    base("XDG_CONFIG_HOME", ".config")
        .join("autostart")
        .join(format!("{}.desktop", crate::APP_ID))
}
