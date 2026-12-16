//! StatusNotifierItem tray icon.

use std::path::PathBuf;

use ksni::menu::{MenuItem, StandardItem, SubMenu};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone)]
pub enum Command {
    Show,
    Flyout,
    OpenFolder(PathBuf),
    OpenDrive,
    Pause(u32),
    Resume,
    SyncNow,
    Quit,
}

pub struct Tray {
    pub commands: UnboundedSender<Command>,
    /// Icon name suffix, such as "-tray" or "-tray-sync-3".
    pub icon: String,
    pub message: String,
    pub paused: bool,
    pub folders: Vec<PathBuf>,
}

fn item(label: &str, command: Command) -> MenuItem<Tray> {
    StandardItem {
        // A single underscore would be read as a mnemonic.
        label: label.replace('_', "__"),
        activate: Box::new(move |tray: &mut Tray| {
            let _ = tray.commands.send(command.clone());
        }),
        ..Default::default()
    }
    .into()
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "gdrive".into()
    }

    fn title(&self) -> String {
        "gdrive".into()
    }

    fn icon_name(&self) -> String {
        format!("{}{}", gds_core::APP_ID, self.icon)
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "gdrive".into(),
            description: self.message.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.commands.send(Command::Flyout);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut menu: Vec<MenuItem<Self>> = vec![
            StandardItem { label: self.message.replace('_', "__"), enabled: false, ..Default::default() }.into(),
            MenuItem::Separator,
            item("Status and recent files", Command::Flyout),
            item("Open gdrive", Command::Show),
        ];
        for folder in &self.folders {
            let name = folder.file_name().unwrap_or(folder.as_os_str()).to_string_lossy();
            menu.push(item(&format!("Open {name}"), Command::OpenFolder(folder.clone())));
        }
        menu.push(item("Open Drive in browser", Command::OpenDrive));
        menu.push(MenuItem::Separator);
        if self.paused {
            menu.push(item("Resume syncing", Command::Resume));
        } else {
            menu.push(
                SubMenu {
                    label: "Pause syncing".into(),
                    submenu: vec![
                        item("For 1 hour", Command::Pause(60)),
                        item("For 8 hours", Command::Pause(480)),
                        item("Until resumed", Command::Pause(0)),
                    ],
                    ..Default::default()
                }
                .into(),
            );
        }
        menu.push(item("Sync now", Command::SyncNow));
        menu.push(MenuItem::Separator);
        menu.push(item("Quit (syncing continues)", Command::Quit));
        menu
    }
}
