//! "Start at login": an XDG autostart entry for the tray plus the user service.

use std::process::Command;

use anyhow::{Context, Result, bail};

const UNIT: &str = "gdrived.service";

pub fn enabled() -> bool {
    gds_core::paths::autostart_file().exists()
}

fn systemctl(args: &[&str]) -> Result<()> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .context("systemctl is not available")?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

pub fn start_service() -> Result<()> {
    systemctl(&["start", UNIT])
}

pub fn set(on: bool) -> Result<()> {
    let file = gds_core::paths::autostart_file();
    if on {
        std::fs::create_dir_all(file.parent().context("no parent")?)?;
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=gdrive\nExec=gdrive --background\nIcon={}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
            gds_core::APP_ID
        );
        std::fs::write(file, entry)?;
        systemctl(&["enable", "--now", UNIT])
    } else {
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        systemctl(&["disable", UNIT])
    }
}
