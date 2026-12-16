//! The compact panel opened from the tray: status, recent files, quick actions.
//! Wayland decides where it appears; applications cannot place windows.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gds_core::status::State;
use gtk::{gdk, glib, pango};

use crate::client::{Snapshot, call};
use crate::util::{ago, open_folder, open_uri, size};
use crate::window::Ui;

pub struct Flyout {
    window: adw::Window,
    account: gtk::Label,
    status_icon: gtk::Image,
    spinner: gtk::Spinner,
    status: gtk::Label,
    detail: gtk::Label,
    files: gtk::ListBox,
    empty: adw::StatusPage,
    scroll: gtk::ScrolledWindow,
    quota: gtk::LevelBar,
    quota_text: gtk::Label,
    pause_icon: adw::ButtonContent,
    paused: Cell<bool>,
    folders: RefCell<Vec<PathBuf>>,
    shown: RefCell<String>,
}

fn label(classes: &[&str]) -> gtk::Label {
    let label = gtk::Label::new(None);
    label.set_xalign(0.0);
    label.set_ellipsize(pango::EllipsizeMode::Middle);
    label.set_css_classes(classes);
    label
}

fn action(icon: &str, text: &str) -> (gtk::Button, adw::ButtonContent) {
    let content = adw::ButtonContent::builder().icon_name(icon).label(text).build();
    let button = gtk::Button::builder().child(&content).hexpand(true).build();
    button.add_css_class("flat");
    (button, content)
}

/// A file line: icon by type, name, and what happened.
fn file_row(path: &str, note: &str, busy: bool) -> gtk::Box {
    // For moves, show where the file ended up.
    let path = path.rsplit(" → ").next().unwrap_or(path);
    let name = path.rsplit('/').next().unwrap_or(path);
    let (mime, _) = gtk::gio::content_type_guess(Some(name), None::<&[u8]>);
    let icon = gtk::Image::from_gicon(&gtk::gio::content_type_get_symbolic_icon(&mime));
    icon.set_pixel_size(20);
    let title = label(&[]);
    title.set_text(name);
    title.set_tooltip_text(Some(path));
    let subtitle = label(&["caption", "dim-label"]);
    subtitle.set_text(note);
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    text.append(&title);
    text.append(&subtitle);
    let line = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    line.set_margin_start(14);
    line.set_margin_end(14);
    line.set_margin_top(8);
    line.set_margin_bottom(8);
    line.append(&icon);
    line.append(&text);
    if busy {
        line.append(&{ let s = gtk::Spinner::new(); s.start(); s });
    }
    line
}

impl Flyout {
    pub fn new(app: &adw::Application, ui: &Rc<Ui>) -> Rc<Self> {
        let window = adw::Window::builder()
            .application(app)
            .title("gdrive")
            .default_width(360)
            .default_height(500)
            .resizable(false)
            .hide_on_close(true)
            .build();

        let logo = gtk::Image::from_icon_name(gds_core::APP_ID);
        logo.set_pixel_size(32);
        let name = label(&["heading"]);
        name.set_text("gdrive");
        let account = label(&["caption", "dim-label"]);
        let who = gtk::Box::new(gtk::Orientation::Vertical, 0);
        who.set_hexpand(true);
        who.append(&name);
        who.append(&account);
        let settings = gtk::Button::from_icon_name("emblem-system-symbolic");
        settings.add_css_class("flat");
        settings.set_tooltip_text(Some("Open gdrive"));
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        header.set_margin_start(14);
        header.set_margin_end(10);
        header.set_margin_top(10);
        header.set_margin_bottom(10);
        header.append(&logo);
        header.append(&who);
        header.append(&settings);

        let status_icon = gtk::Image::from_icon_name("object-select-symbolic");
        status_icon.set_pixel_size(22);
        let spinner = gtk::Spinner::new();
        spinner.start();
        spinner.set_size_request(22, 22);
        let status = label(&["heading"]);
        let detail = label(&["caption", "dim-label"]);
        let state = gtk::Box::new(gtk::Orientation::Vertical, 0);
        state.set_hexpand(true);
        state.append(&status);
        state.append(&detail);
        let banner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        banner.add_css_class("card");
        banner.set_margin_start(10);
        banner.set_margin_end(10);
        banner.set_margin_bottom(8);
        let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        inner.set_margin_start(12);
        inner.set_margin_end(12);
        inner.set_margin_top(10);
        inner.set_margin_bottom(10);
        inner.set_hexpand(true);
        inner.append(&status_icon);
        inner.append(&spinner);
        inner.append(&state);
        banner.append(&inner);

        let files = gtk::ListBox::new();
        files.set_selection_mode(gtk::SelectionMode::None);
        files.add_css_class("background");
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&files)
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("folder-symbolic")
            .title("No recent files")
            .vexpand(true)
            .build();
        empty.add_css_class("compact");

        let quota = gtk::LevelBar::new();
        let quota_text = label(&["caption", "dim-label"]);
        let storage = gtk::Box::new(gtk::Orientation::Vertical, 4);
        storage.set_margin_start(14);
        storage.set_margin_end(14);
        storage.set_margin_top(8);
        storage.set_margin_bottom(4);
        storage.append(&quota);
        storage.append(&quota_text);

        let (folder, _) = action("folder-open-symbolic", "Folder");
        let (web, _) = action("web-browser-symbolic", "Drive");
        let (pause, pause_icon) = action("media-playback-pause-symbolic", "Pause");
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        actions.set_homogeneous(true);
        actions.set_margin_start(6);
        actions.set_margin_end(6);
        actions.set_margin_bottom(6);
        actions.append(&folder);
        actions.append(&web);
        actions.append(&pause);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        for widget in [
            header.upcast_ref::<gtk::Widget>(),
            banner.upcast_ref(),
            scroll.upcast_ref(),
            empty.upcast_ref(),
            gtk::Separator::new(gtk::Orientation::Horizontal).upcast_ref(),
            storage.upcast_ref(),
            actions.upcast_ref(),
        ] {
            body.append(widget);
        }
        // No title bar, but the empty parts can still drag the panel.
        window.set_content(Some(&gtk::WindowHandle::builder().child(&body).build()));

        let this = Rc::new(Self {
            window,
            account,
            status_icon,
            spinner,
            status,
            detail,
            files,
            empty,
            scroll,
            quota,
            quota_text,
            pause_icon,
            paused: Cell::new(false),
            folders: RefCell::default(),
            shown: RefCell::new("\0".into()),
        });

        // Dismiss on Escape or when another window takes focus.
        let keys = gtk::EventControllerKey::new();
        let window = this.window.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                window.set_visible(false);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        this.window.add_controller(keys);
        let had_focus = Cell::new(false);
        this.window.connect_is_active_notify(move |window| {
            if window.is_active() {
                had_focus.set(true);
            } else if had_focus.replace(false) {
                window.set_visible(false);
            }
        });

        let (main, window) = (ui.window.clone(), this.window.clone());
        settings.connect_clicked(move |_| {
            window.set_visible(false);
            main.present();
        });
        let weak = Rc::downgrade(&this);
        folder.connect_clicked(move |_| {
            let Some(this) = weak.upgrade() else { return };
            if let Some(path) = this.folders.borrow().first() {
                open_folder(path, Some(this.window.upcast_ref()));
            }
        });
        let window = this.window.clone();
        web.connect_clicked(move |_| {
            open_uri("https://drive.google.com/drive/my-drive", Some(window.upcast_ref()));
        });
        let (weak, ui) = (Rc::downgrade(&this), ui.clone());
        pause.connect_clicked(move |_| {
            let Some(this) = weak.upgrade() else { return };
            if this.paused.get() {
                ui.run(call(|d| async move { d.resume().await }));
            } else {
                ui.run(call(|d| async move { d.pause(0).await }));
            }
        });
        this
    }

    pub fn present(&self) {
        self.window.present();
    }

    pub fn toggle(&self) {
        if self.window.is_visible() {
            self.window.set_visible(false);
        } else {
            self.present();
        }
    }

    pub fn is_visible(&self) -> bool {
        self.window.is_visible()
    }

    pub fn show(&self, s: &Snapshot) {
        let status = &s.status;
        let busy = status.state == State::Syncing;
        self.account.set_text(status.account.as_deref().unwrap_or("Not signed in"));
        self.spinner.set_visible(busy);
        self.status_icon.set_visible(!busy);
        self.status_icon.set_icon_name(Some(match status.state {
            State::Idle => "object-select-symbolic",
            State::Paused => "media-playback-pause-symbolic",
            State::Offline => "network-offline-symbolic",
            _ => "dialog-warning-symbolic",
        }));
        self.status.set_text(&status.message);
        let total: usize = status.roots.iter().map(|r| r.files).sum();
        self.detail.set_text(&if busy && !status.transferring.is_empty() {
            format!("{} in progress", status.transferring.len())
        } else if status.pending > 0 {
            format!("{} issue(s) need attention", status.pending)
        } else {
            format!("{total} files in {} folders", s.config.roots.len())
        });

        self.paused.set(s.config.paused);
        let (icon, text) = if s.config.paused {
            ("media-playback-start-symbolic", "Resume")
        } else {
            ("media-playback-pause-symbolic", "Pause")
        };
        self.pause_icon.set_icon_name(icon);
        self.pause_icon.set_label(text);
        *self.folders.borrow_mut() = s.config.roots.iter().map(|r| r.local_path.clone()).collect();

        let limit = status.quota_limit;
        self.quota.set_visible(limit > 0);
        self.quota.set_value((status.quota_used as f64 / limit.max(1) as f64).min(1.0));
        self.quota_text.set_text(&if limit == 0 {
            format!("{} used", size(status.quota_used))
        } else {
            format!("{} of {} used", size(status.quota_used), size(limit))
        });

        // Rebuilt only when something changed, so scrolling is not disturbed.
        let recent = &s.activity[..s.activity.len().min(20)];
        let key = format!(
            "{:?}{}{}",
            status.transferring,
            serde_json::to_string(recent).unwrap_or_default(),
            gds_core::now_secs() / 60
        );
        if *self.shown.borrow() == key {
            return;
        }
        *self.shown.borrow_mut() = key;
        self.files.remove_all();
        for path in &status.transferring {
            self.files.append(&file_row(path, "Syncing…", true));
        }
        for a in recent {
            self.files.append(&file_row(&a.path, &format!("{} · {}", a.action, ago(a.time)), false));
        }
        let any = !recent.is_empty() || !status.transferring.is_empty();
        self.scroll.set_visible(any);
        self.empty.set_visible(!any);
    }
}
