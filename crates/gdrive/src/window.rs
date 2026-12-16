//! The main window. It re-reads the daemon every two seconds and rebuilds only
//! the lists whose data changed.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use adw::prelude::*;
use gds_core::config::{Config, RootConfig, SyncMode};
use gds_core::status::State;
use gtk::glib;

use crate::client::{self, Snapshot, call};
use crate::util::{ago, button, dialog, open_folder, open_uri, pattern_editor, patterns, row, size};
use crate::{autostart, dialogs};

/// A preferences group whose rows are replaced on refresh.
struct List {
    group: adw::PreferencesGroup,
    rows: RefCell<Vec<gtk::Widget>>,
    shown: RefCell<String>,
}

impl List {
    fn new(title: &str) -> Self {
        let group = adw::PreferencesGroup::new();
        group.set_title(title);
        Self { group, rows: RefCell::default(), shown: RefCell::new("\0".into()) }
    }

    /// True when `key` differs from what is on screen; the list is then empty.
    fn changed(&self, key: String) -> bool {
        if *self.shown.borrow() == key {
            return false;
        }
        *self.shown.borrow_mut() = key;
        for row in self.rows.borrow_mut().drain(..) {
            self.group.remove(&row);
        }
        true
    }

    fn add(&self, row: &impl IsA<gtk::Widget>) {
        self.group.add(row);
        self.rows.borrow_mut().push(row.clone().upcast());
    }
}

pub struct Ui {
    pub window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    banner: adw::Banner,
    account: adw::PreferencesGroup,
    status_row: adw::ActionRow,
    quota_row: adw::ActionRow,
    quota_bar: gtk::LevelBar,
    pause: gtk::Button,
    totals: List,
    folders: List,
    activity: List,
    issues: List,
    upload: adw::SpinRow,
    download: adw::SpinRow,
    poll: adw::SpinRow,
    mass: adw::SpinRow,
    metered: adw::SwitchRow,
    latest: RefCell<Snapshot>,
    /// Folder rows the user has open, kept across rebuilds.
    open_folders: Rc<RefCell<HashSet<String>>>,
}

fn spin(title: &str, min: f64, max: f64) -> adw::SpinRow {
    let row = adw::SpinRow::with_range(min, max, 1.0);
    row.set_title(title);
    row
}

fn page(groups: &[&adw::PreferencesGroup]) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::new();
    for group in groups {
        page.add(*group);
    }
    page
}

impl Ui {
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("gdrive")
            .default_width(760)
            .default_height(640)
            .width_request(360)
            .height_request(360)
            .build();

        // Overview
        let account = adw::PreferencesGroup::new();
        account.set_title("Connect to Google Drive");
        account.set_description(Some("Your browser opens so you can sign in to Google."));
        let status_row = row("Connecting…", "");
        let pause = gtk::Button::with_label("Pause");
        pause.set_valign(gtk::Align::Center);
        status_row.add_suffix(&pause);
        status_row.add_suffix(&button("Sync now", || {
            glib::spawn_future_local(call(|d| async move { d.sync_now().await }));
        }));
        let quota_row = row("Storage", "");
        let quota_bar = gtk::LevelBar::new();
        quota_bar.set_valign(gtk::Align::Center);
        quota_bar.set_width_request(160);
        quota_row.add_suffix(&quota_bar);
        let overview = adw::PreferencesGroup::new();
        overview.add(&status_row);
        overview.add(&quota_row);
        let totals = List::new("Folders");

        // Folders, activity, issues
        let folders = List::new("Synced folders");
        let add = gtk::Button::with_label("Add folder…");
        add.add_css_class("suggested-action");
        folders.group.set_header_suffix(Some(&add));
        folders.group.set_description(Some("Files stay on this computer; a copy is kept on Drive."));
        let activity = List::new("Recent activity");
        let issues = List::new("Conflicts and problems");

        // Settings
        let general = adw::PreferencesGroup::new();
        general.set_title("General");
        let start = adw::SwitchRow::new();
        start.set_title("Start at login");
        start.set_active(autostart::enabled());
        general.add(&start);
        let metered = adw::SwitchRow::new();
        metered.set_title("Pause on metered networks");
        general.add(&metered);
        let network = adw::PreferencesGroup::new();
        network.set_title("Network");
        network.set_description(Some("A limit of 0 means unlimited."));
        let upload = spin("Upload limit (KB/s)", 0.0, 1_000_000.0);
        let download = spin("Download limit (KB/s)", 0.0, 1_000_000.0);
        let poll = spin("Check Drive every (seconds)", 5.0, 3600.0);
        network.add(&upload);
        network.add(&download);
        network.add(&poll);
        let safety = adw::PreferencesGroup::new();
        safety.set_title("Safety and exclusions");
        let mass = spin("Ask before deleting more than (items)", 1.0, 100_000.0);
        safety.add(&mass);
        let excluded = row("Excluded everywhere", "Patterns applied to all folders");
        safety.add(&excluded);
        let save = adw::PreferencesGroup::new();
        let apply = button("Save settings", || {});
        apply.add_css_class("suggested-action");
        apply.set_halign(gtk::Align::End);
        save.add(&apply);
        let session = adw::PreferencesGroup::new();
        session.set_title("Account");
        let sign_out = row("Sign out", "Files stay on this computer and on Drive");
        session.add(&sign_out);

        let stack = adw::ViewStack::new();
        stack.add_titled_with_icon(
            &page(&[&account, &overview, &totals.group]),
            Some("overview"),
            "Overview",
            "user-home-symbolic",
        );
        stack.add_titled_with_icon(&page(&[&folders.group]), Some("folders"), "Folders", "folder-symbolic");
        stack.add_titled_with_icon(&page(&[&activity.group]), Some("activity"), "Activity", "view-list-symbolic");
        let issues_page = stack.add_titled_with_icon(
            &page(&[&issues.group]),
            Some("issues"),
            "Issues",
            "dialog-warning-symbolic",
        );
        issues_page.set_use_underline(false);
        stack.add_titled_with_icon(
            &page(&[&general, &network, &safety, &save, &session]),
            Some("settings"),
            "Settings",
            "emblem-system-symbolic",
        );
        let switcher = adw::ViewSwitcher::new();
        switcher.set_stack(Some(&stack));
        switcher.set_policy(adw::ViewSwitcherPolicy::Wide);
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&switcher));
        let banner = adw::Banner::new("The sync service is not running");
        banner.set_button_label(Some("Start"));
        let bar = adw::ViewSwitcherBar::new();
        bar.set_stack(Some(&stack));
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.add_top_bar(&banner);
        view.add_bottom_bar(&bar);
        view.set_content(Some(&stack));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&view));
        window.set_content(Some(&toasts));

        // Narrow windows move the page switcher to the bottom.
        let narrow = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            620.0,
            adw::LengthUnit::Sp,
        ));
        narrow.add_setter(&bar, "reveal", Some(&true.to_value()));
        narrow.add_setter(&header, "title-widget", Some(&None::<gtk::Widget>.to_value()));
        window.add_breakpoint(narrow);

        let ui = Rc::new(Self {
            window,
            toasts,
            banner,
            account,
            status_row,
            quota_row,
            quota_bar,
            pause,
            totals,
            folders,
            activity,
            issues,
            upload,
            download,
            poll,
            mass,
            metered,
            latest: RefCell::default(),
            open_folders: Rc::default(),
        });
        ui.sign_in_rows();
        ui.settings_actions(&start, &apply, &excluded, &sign_out);

        let weak = Rc::downgrade(&ui);
        add.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                dialogs::add_folder(&ui);
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.pause.connect_clicked(move |_| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.latest.borrow().config.paused {
                ui.run(call(|d| async move { d.resume().await }));
            } else {
                ui.run(call(|d| async move { d.pause(0).await }));
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.banner.connect_button_clicked(move |_| {
            if let Some(ui) = weak.upgrade()
                && let Err(e) = autostart::start_service() {
                    ui.toast(&format!("{e:#}"));
                }
        });
        ui
    }

    pub fn toast(&self, text: &str) {
        let toast = adw::Toast::new("");
        toast.set_use_markup(false);
        toast.set_title(text);
        toast.set_timeout(6);
        self.toasts.add_toast(toast);
    }

    /// Runs a daemon call, showing any error, then refreshes.
    pub fn run<T: 'static>(self: &Rc<Self>, future: impl Future<Output = anyhow::Result<T>> + 'static) {
        let ui = self.clone();
        glib::spawn_future_local(async move {
            if let Err(e) = future.await {
                ui.toast(&format!("{e:#}"));
            }
            ui.refresh().await;
        });
    }

    fn sign_in_rows(self: &Rc<Self>) {
        let google = gtk::Button::with_label("Continue with Google");
        google.add_css_class("suggested-action");
        google.add_css_class("pill");
        google.set_halign(gtk::Align::Center);
        let weak = Rc::downgrade(self);
        google.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.sign_in(String::new());
            }
        });
        self.account.add(&google);
    }

    /// Shown when the package carries no Google client of its own.
    fn client_setup(self: &Rc<Self>) {
        let text = gtk::Label::new(Some(
            "Google needs this app to be registered once. Create a \"Desktop app\" OAuth client in the Google Cloud console, download its JSON file and choose it here. After that, signing in is just the Continue with Google button.",
        ));
        text.set_wrap(true);
        text.set_xalign(0.0);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
        content.append(&text);
        let window = self.window.clone();
        content.append(&button("Open the Google Cloud console", move || {
            open_uri("https://console.cloud.google.com/auth/clients", Some(window.upcast_ref()));
        }));
        let (dialog, choose) = dialog("One-time setup", &content, "Choose file…");
        dialog.present(Some(&self.window));
        let ui = self.clone();
        choose.connect_clicked(move |_| {
            let (ui, dialog) = (ui.clone(), dialog.clone());
            glib::spawn_future_local(async move {
                let chooser = gtk::FileDialog::builder().title("Google client JSON").build();
                let Ok(file) = chooser.open_future(Some(&ui.window)).await else { return };
                match file.path().map(std::fs::read_to_string) {
                    Some(Ok(json)) => {
                        dialog.close();
                        ui.sign_in(json);
                    }
                    _ => ui.toast("Cannot read that file"),
                }
            });
        });
    }

    fn sign_in(self: &Rc<Self>, json: String) {
        let ui = self.clone();
        glib::spawn_future_local(async move {
            match call(|d| async move { d.sign_in(&json).await }).await {
                Ok(url) => {
                    open_uri(&url, Some(ui.window.upcast_ref()));
                    ui.toast("Finish signing in using your browser");
                }
                // The daemon's wording for "there is no client to sign in with".
                Err(e) if e.to_string().contains("no Google client") => ui.client_setup(),
                Err(e) => ui.toast(&format!("{e:#}")),
            }
        });
    }

    fn settings_actions(
        self: &Rc<Self>,
        start: &adw::SwitchRow,
        apply: &gtk::Button,
        excluded: &adw::ActionRow,
        sign_out: &adw::ActionRow,
    ) {
        let weak = Rc::downgrade(self);
        start.connect_active_notify(move |row| {
            let Some(ui) = weak.upgrade() else { return };
            if row.is_active() != autostart::enabled()
                && let Err(e) = autostart::set(row.is_active()) {
                    ui.toast(&format!("{e:#}"));
                }
        });
        let weak = Rc::downgrade(self);
        apply.connect_clicked(move |_| {
            let Some(ui) = weak.upgrade() else { return };
            let mut config = ui.latest.borrow().config.clone();
            config.upload_kib_per_sec = ui.upload.value() as u64;
            config.download_kib_per_sec = ui.download.value() as u64;
            config.poll_seconds = ui.poll.value() as u64;
            config.mass_delete_limit = ui.mass.value() as usize;
            config.pause_on_metered = ui.metered.is_active();
            ui.save_settings(config);
        });
        let weak = Rc::downgrade(self);
        excluded.add_suffix(&button("Edit…", move || {
            let Some(ui) = weak.upgrade() else { return };
            let config = ui.latest.borrow().config.clone();
            let (frame, view) = pattern_editor(&config.global_ignore);
            let (dialog, confirm) = dialog("Excluded everywhere", &frame, "Save");
            dialog.present(Some(&ui.window));
            confirm.connect_clicked(move |_| {
                let mut next = config.clone();
                next.global_ignore = patterns(&view);
                ui.save_settings(next);
                dialog.close();
            });
        }));
        let weak = Rc::downgrade(self);
        sign_out.add_suffix(&button("Sign out", move || {
            if let Some(ui) = weak.upgrade() {
                ui.run(call(|d| async move { d.sign_out().await }));
            }
        }));
    }

    fn save_settings(self: &Rc<Self>, config: Config) {
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let Ok(json) = serde_json::to_string(&config) else { return };
            match call(|d| async move { d.update_settings(&json).await }).await {
                Ok(()) => ui.toast("Saved"),
                Err(e) => ui.toast(&format!("{e:#}")),
            }
            ui.refresh().await;
        });
    }

    fn update_root(self: &Rc<Self>, root: RootConfig) {
        let Ok(json) = serde_json::to_string(&root) else { return };
        self.run(call(|d| async move { d.update_root(&json).await }));
    }

    /// Reads the daemon and updates the window. Returns what was read.
    pub async fn refresh(self: &Rc<Self>) -> Option<Snapshot> {
        match client::snapshot().await {
            Ok(snapshot) => {
                self.banner.set_revealed(false);
                self.show(&snapshot);
                Some(snapshot)
            }
            Err(e) => {
                self.banner.set_revealed(true);
                self.status_row.set_title("Service not running");
                self.status_row.set_subtitle(&e.to_string());
                None
            }
        }
    }

    fn show(self: &Rc<Self>, s: &Snapshot) {
        let first = self.latest.borrow().config != s.config;
        *self.latest.borrow_mut() = s.clone();
        let status = &s.status;
        self.account.set_visible(status.state == State::SignedOut);
        self.status_row.set_title(&glib::markup_escape_text(&status.message));
        self.status_row
            .set_subtitle(&glib::markup_escape_text(status.account.as_deref().unwrap_or("")));
        self.pause.set_label(if s.config.paused { "Resume" } else { "Pause" });
        let limit = status.quota_limit;
        self.quota_row.set_subtitle(&if limit == 0 {
            format!("{} used", size(status.quota_used))
        } else {
            format!("{} of {} used", size(status.quota_used), size(limit))
        });
        self.quota_bar.set_visible(limit > 0);
        self.quota_bar
            .set_value((status.quota_used as f64 / limit.max(1) as f64).min(1.0));

        // Settings are only refilled when they change, to keep unsaved edits.
        if first {
            self.upload.set_value(s.config.upload_kib_per_sec as f64);
            self.download.set_value(s.config.download_kib_per_sec as f64);
            self.poll.set_value(s.config.poll_seconds as f64);
            self.mass.set_value(s.config.mass_delete_limit as f64);
            self.metered.set_active(s.config.pause_on_metered);
        }

        let totals = serde_json::to_string(&(&status.roots, &s.config.roots)).unwrap_or_default();
        if self.totals.changed(format!("{totals}{}", gds_core::now_secs() / 60)) {
            for root in &s.config.roots {
                let state = status.roots.iter().find(|r| r.id == root.id);
                let detail = match state {
                    Some(r) => match (&r.error, r.last_sync) {
                        (Some(e), _) => e.clone(),
                        (None, Some(t)) => format!("{} files, {} · synced {}", r.files, size(r.bytes), ago(t)),
                        _ => "Waiting for the first sync".into(),
                    },
                    None => "Waiting for the first sync".into(),
                };
                let line = row(&root.local_path.display().to_string(), &detail);
                let path = root.local_path.clone();
                let weak = Rc::downgrade(self);
                line.add_suffix(&button("Open", move || {
                    if let Some(ui) = weak.upgrade() {
                        open_folder(&path, Some(ui.window.upcast_ref()));
                    }
                }));
                self.totals.add(&line);
            }
            if s.config.roots.is_empty() {
                self.totals.add(&row("No folders yet", "Add one on the Folders page"));
            }
        }

        if self.folders.changed(serde_json::to_string(&s.config.roots).unwrap_or_default()) {
            for root in &s.config.roots {
                self.folders.add(&self.folder_row(root));
            }
        }

        let key = format!(
            "{}{}",
            serde_json::to_string(&s.activity).unwrap_or_default(),
            gds_core::now_secs() / 60
        );
        if self.activity.changed(key) {
            for a in &s.activity {
                self.activity.add(&row(&a.path, &format!("{} · {}", a.action, ago(a.time))));
            }
            if s.activity.is_empty() {
                self.activity.add(&row("Nothing yet", ""));
            }
        }

        if self.issues.changed(serde_json::to_string(&s.issues).unwrap_or_default()) {
            for issue in &s.issues {
                let folder = s.config.root(&issue.root_id).map(|r| r.local_path.display().to_string());
                let title = match (issue.path.is_empty(), folder) {
                    (true, Some(folder)) => folder,
                    _ => issue.path.clone(),
                };
                let line = row(&title, &issue.detail);
                line.set_subtitle_lines(4);
                let weak = Rc::downgrade(self);
                if issue.kind == "mass_delete" {
                    let root = issue.root_id.clone();
                    let confirm = button("Delete them", move || {
                        if let Some(ui) = weak.upgrade() {
                            let root = root.clone();
                            ui.run(call(|d| async move { d.confirm_deletes(&root).await }));
                        }
                    });
                    confirm.add_css_class("destructive-action");
                    line.add_suffix(&confirm);
                } else {
                    let id = issue.id;
                    line.add_suffix(&button("Dismiss", move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.run(call(move |d| async move { d.dismiss_issue(id).await }));
                        }
                    }));
                }
                self.issues.add(&line);
            }
            if s.issues.is_empty() {
                self.issues.add(&row("No problems", ""));
            }
        }
    }

    fn folder_row(self: &Rc<Self>, root: &RootConfig) -> adw::ExpanderRow {
        let expander = adw::ExpanderRow::new();
        expander.set_use_markup(false);
        expander.set_title(&root.local_path.display().to_string());
        expander.set_subtitle(&format!(
            "{} → {}",
            if root.mode == SyncMode::Backup { "Backup" } else { "Two-way sync" },
            root.remote_path
        ));

        expander.set_expanded(self.open_folders.borrow().contains(&root.id));
        let (open, id) = (self.open_folders.clone(), root.id.clone());
        expander.connect_expanded_notify(move |row| {
            if row.is_expanded() {
                open.borrow_mut().insert(id.clone());
            } else {
                open.borrow_mut().remove(&id);
            }
        });

        let mode = adw::ComboRow::new();
        mode.set_title("Mode");
        mode.set_model(Some(&gtk::StringList::new(&["Backup (upload only)", "Two-way sync"])));
        mode.set_selected(u32::from(root.mode == SyncMode::TwoWay));
        let (weak, current) = (Rc::downgrade(self), root.clone());
        mode.connect_selected_notify(move |row| {
            if let Some(ui) = weak.upgrade() {
                let mut next = current.clone();
                next.mode = if row.selected() == 1 { SyncMode::TwoWay } else { SyncMode::Backup };
                ui.update_root(next);
            }
        });
        expander.add_row(&mode);

        type Field = fn(&mut RootConfig) -> &mut bool;
        let switches: [(&str, &str, Field); 5] = [
            ("Pause this folder", "", |r| &mut r.paused),
            ("Delete from Drive too", "Backup mode: deleted files go to the Drive trash", |r| &mut r.propagate_deletes),
            ("Include hidden files", "", |r| &mut r.include_hidden),
            ("Follow .gitignore files", "", |r| &mut r.use_gitignore),
            ("Link files for Google Docs", "Two-way mode", |r| &mut r.link_google_docs),
        ];
        for (title, subtitle, field) in switches {
            let toggle = adw::SwitchRow::new();
            toggle.set_title(title);
            toggle.set_subtitle(subtitle);
            toggle.set_active(*field(&mut root.clone()));
            let (weak, current) = (Rc::downgrade(self), root.clone());
            toggle.connect_active_notify(move |row| {
                if let Some(ui) = weak.upgrade() {
                    let mut next = current.clone();
                    *field(&mut next) = row.is_active();
                    ui.update_root(next);
                }
            });
            expander.add_row(&toggle);
        }

        let exclusions = row("Excluded files and folders", &root.ignore.join(", "));
        let (weak, current) = (Rc::downgrade(self), root.clone());
        exclusions.add_suffix(&button("Edit…", move || {
            let Some(ui) = weak.upgrade() else { return };
            let (frame, view) = pattern_editor(&current.ignore);
            let (dialog, confirm) = dialog("Exclusions (one pattern per line)", &frame, "Save");
            dialog.present(Some(&ui.window));
            let current = current.clone();
            confirm.connect_clicked(move |_| {
                let mut next = current.clone();
                next.ignore = patterns(&view);
                ui.update_root(next);
                dialog.close();
            });
        }));
        expander.add_row(&exclusions);

        let remove = row("Stop syncing this folder", "No files are deleted on either side");
        let (weak, id) = (Rc::downgrade(self), root.id.clone());
        let stop = button("Remove", move || {
            if let Some(ui) = weak.upgrade() {
                let id = id.clone();
                ui.run(call(|d| async move { d.remove_root(&id).await }));
            }
        });
        stop.add_css_class("destructive-action");
        remove.add_suffix(&stop);
        expander.add_row(&remove);
        expander
    }
}
