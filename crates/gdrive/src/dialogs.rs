//! "Add folder" and the Drive folder picker.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gds_core::config::{NewRoot, SyncMode};
use gds_core::status::{Preview, RemoteFolder};
use gtk::glib;

use crate::client::call;
use crate::util::{button, dialog, pattern_editor, patterns, row, size};
use crate::window::Ui;

pub fn add_folder(ui: &Rc<Ui>) {
    let ui = ui.clone();
    glib::spawn_future_local(async move {
        let chooser = gtk::FileDialog::builder().title("Choose a folder to sync").build();
        let Ok(file) = chooser.select_folder_future(Some(&ui.window)).await else { return };
        match file.path() {
            Some(path) => options(&ui, path),
            None => ui.toast("Only local folders can be synced"),
        }
    });
}

pub fn options(ui: &Rc<Ui>, path: PathBuf) {
    let group = adw::PreferencesGroup::new();
    let mode = adw::ComboRow::new();
    mode.set_title("Mode");
    mode.set_model(Some(&gtk::StringList::new(&["Backup (upload only)", "Two-way sync"])));
    group.add(&mode);
    let keep = adw::SwitchRow::new();
    keep.set_title("Keep files on Drive when deleted here");
    group.add(&keep);
    let destination = row("Drive folder", "New folder under “gdrive backups”");
    let chosen: Rc<RefCell<Option<RemoteFolder>>> = Rc::default();
    let (weak, target, line) = (Rc::downgrade(ui), chosen.clone(), destination.clone());
    destination.add_suffix(&button("Choose…", move || {
        if let Some(ui) = weak.upgrade() {
            pick_remote(&ui, target.clone(), line.clone());
        }
    }));
    group.add(&destination);
    let summary = row("Contents", "Counting…");
    group.add(&summary);

    let label = gtk::Label::new(Some("Leave out (one pattern per line, e.g. *.iso or build/)"));
    label.set_wrap(true);
    label.set_xalign(0.0);
    let (frame, view) = pattern_editor(&[]);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.append(&gtk::Label::builder().label(path.display().to_string()).wrap(true).xalign(0.0).build());
    content.append(&group);
    content.append(&label);
    content.append(&frame);
    let (window, confirm) = dialog("Add folder", &content, "Add");

    let request = {
        let (mode, keep, view, chosen) = (mode.clone(), keep.clone(), view.clone(), chosen.clone());
        move || {
            let chosen = chosen.borrow();
            serde_json::to_string(&NewRoot {
                local_path: path.clone(),
                remote_folder_id: chosen.as_ref().map(|f| f.id.clone()).unwrap_or_default(),
                remote_path: chosen.as_ref().map(|f| f.name.clone()).unwrap_or_default(),
                mode: if mode.selected() == 1 { SyncMode::TwoWay } else { SyncMode::Backup },
                ignore: patterns(&view),
                keep_deleted: keep.is_active(),
            })
            .unwrap_or_default()
        }
    };
    let count = {
        let (request, summary) = (request.clone(), summary.clone());
        move || {
            let (json, summary) = (request(), summary.clone());
            summary.set_subtitle("Counting…");
            glib::spawn_future_local(async move {
                let text = match call(|d| async move { d.preview(&json).await }).await {
                    Ok(out) => match serde_json::from_str::<Preview>(&out) {
                        Ok(p) => format!("{} files, {} · {} items left out", p.files, size(p.bytes), p.excluded.len()),
                        Err(e) => e.to_string(),
                    },
                    Err(e) => e.to_string(),
                };
                summary.set_subtitle(&glib::markup_escape_text(&text));
            });
        }
    };
    count();
    summary.add_suffix(&button("Recount", count));

    window.present(Some(&ui.window));
    let ui = ui.clone();
    confirm.connect_clicked(move |confirm| {
        let (ui, window, json, confirm) = (ui.clone(), window.clone(), request(), confirm.clone());
        confirm.set_sensitive(false);
        glib::spawn_future_local(async move {
            match call(|d| async move { d.add_root(&json).await }).await {
                Ok(_) => {
                    window.close();
                    ui.refresh().await;
                }
                Err(e) => {
                    confirm.set_sensitive(true);
                    ui.toast(&format!("{e:#}"));
                    window.close();
                }
            }
        });
    });
}

/// Browses Drive one folder at a time.
fn pick_remote(ui: &Rc<Ui>, chosen: Rc<RefCell<Option<RemoteFolder>>>, line: adw::ActionRow) {
    let group = adw::PreferencesGroup::new();
    let (window, confirm) = dialog("Choose a Drive folder", &group, "Use this folder");
    confirm.set_sensitive(false);
    let trail: Rc<RefCell<Vec<RemoteFolder>>> = Rc::default();
    show_level(ui.clone(), group, confirm.clone(), trail.clone(), Rc::default());
    window.present(Some(&ui.window));
    let dialog = window.clone();
    confirm.connect_clicked(move |_| {
        let trail = trail.borrow();
        if let Some(last) = trail.last() {
            let path: Vec<&str> = trail.iter().map(|f| f.name.as_str()).collect();
            let folder = RemoteFolder { id: last.id.clone(), name: format!("My Drive/{}", path.join("/")) };
            line.set_subtitle(&glib::markup_escape_text(&folder.name));
            *chosen.borrow_mut() = Some(folder);
        }
        dialog.close();
    });
}

fn show_level(
    ui: Rc<Ui>,
    group: adw::PreferencesGroup,
    confirm: gtk::Button,
    trail: Rc<RefCell<Vec<RemoteFolder>>>,
    rows: Rc<RefCell<Vec<adw::ActionRow>>>,
) {
    let parent = trail.borrow().last().map_or_else(|| "root".to_string(), |f| f.id.clone());
    confirm.set_sensitive(parent != "root");
    let names: Vec<String> = trail.borrow().iter().map(|f| f.name.clone()).collect();
    group.set_title(&glib::markup_escape_text(&format!("My Drive/{}", names.join("/"))));
    glib::spawn_future_local(async move {
        let listing = call(|d| async move { d.remote_folders(&parent).await }).await;
        for old in rows.borrow_mut().drain(..) {
            group.remove(&old);
        }
        let folders: Vec<RemoteFolder> = match listing.and_then(|j| Ok(serde_json::from_str(&j)?)) {
            Ok(folders) => folders,
            Err(e) => return ui.toast(&format!("{e:#}")),
        };
        let mut entries: Vec<(String, Option<RemoteFolder>)> = Vec::new();
        if !trail.borrow().is_empty() {
            entries.push(("‹ Back".into(), None));
        }
        entries.extend(folders.into_iter().map(|f| (f.name.clone(), Some(f))));
        for (name, folder) in entries {
            let line = row(&name, "");
            line.set_activatable(true);
            let (ui, group_, confirm, trail, rows_) =
                (ui.clone(), group.clone(), confirm.clone(), trail.clone(), rows.clone());
            line.connect_activated(move |_| {
                match &folder {
                    Some(f) => trail.borrow_mut().push(f.clone()),
                    None => {
                        trail.borrow_mut().pop();
                    }
                }
                show_level(ui.clone(), group_.clone(), confirm.clone(), trail.clone(), rows_.clone());
            });
            group.add(&line);
            rows.borrow_mut().push(line);
        }
    });
}
