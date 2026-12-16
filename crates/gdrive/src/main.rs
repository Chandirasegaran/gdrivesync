//! gdrive window and tray icon. `--background` starts with only the tray;
//! `--add <folder>` opens the "Add folder" dialog for that folder;
//! `--flyout` opens the compact status panel.

mod autostart;
mod client;
mod dialogs;
mod flyout;
mod tray;
mod util;
mod window;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gds_core::status::State;
use gtk::{gio, glib};
use ksni::TrayMethods;

use crate::client::{call, runtime};
use crate::flyout::Flyout;
use crate::tray::{Command, Tray};
use crate::window::Ui;

struct App {
    ui: Rc<Ui>,
    flyout: Rc<Flyout>,
    /// With a tray, closing the window only hides it.
    has_tray: Cell<bool>,
}

fn start(app: &adw::Application, visible: bool) -> Rc<App> {
    let ui = Ui::new(app);
    let flyout = Flyout::new(app, &ui);
    let this = Rc::new(App { ui, flyout, has_tray: Cell::new(false) });
    // Keeps running when the window is hidden.
    let hold = app.hold();

    let weak = Rc::downgrade(&this);
    let application = app.clone();
    this.ui.window.connect_close_request(move |window| {
        let hide = weak.upgrade().is_some_and(|a| a.has_tray.get());
        if hide {
            window.set_visible(false);
            glib::Propagation::Stop
        } else {
            application.quit();
            glib::Propagation::Proceed
        }
    });

    let (commands, mut received) = tokio::sync::mpsc::unbounded_channel();
    let tray = Tray {
        commands,
        icon: "-tray".into(),
        message: "Starting…".into(),
        paused: false,
        folders: Vec::new(),
    };
    let app_ = app.clone();
    let this_ = this.clone();
    glib::spawn_future_local(async move {
        let _hold = hold;
        let handle = runtime().spawn(tray.spawn()).await.ok().and_then(Result::ok);
        this_.has_tray.set(handle.is_some());
        if handle.is_none() && !visible && !this_.flyout.is_visible() {
            // No tray on this desktop: nothing to show, the daemon keeps syncing.
            app_.quit();
            return;
        }
        let commands = {
            let this = this_.clone();
            let app = app_.clone();
            async move {
                while let Some(command) = received.recv().await {
                    let ui = &this.ui;
                    let parent = Some(ui.window.upcast_ref::<gtk::Window>());
                    match command {
                        Command::Show => ui.window.present(),
                        Command::Flyout => this.flyout.toggle(),
                        Command::OpenFolder(path) => util::open_folder(&path, parent),
                        Command::OpenDrive => util::open_uri("https://drive.google.com/drive/my-drive", parent),
                        Command::Pause(minutes) => ui.run(call(move |d| async move { d.pause(minutes).await })),
                        Command::Resume => ui.run(call(|d| async move { d.resume().await })),
                        Command::SyncNow => ui.run(call(|d| async move { d.sync_now().await })),
                        Command::Quit => app.quit(),
                    }
                }
            }
        };
        glib::spawn_future_local(commands);
        // What the tray shows, and until when the sync animation runs.
        let shown: Rc<RefCell<(&'static str, Instant)>> = Rc::new(RefCell::new(("-tray", Instant::now())));
        if let Some(handle) = handle.clone() {
            let shown = shown.clone();
            let mut frame = 0;
            let mut current = String::new();
            glib::timeout_add_local(Duration::from_millis(120), move || {
                let (steady, until) = *shown.borrow();
                let icon = if Instant::now() < until {
                    frame = (frame + 1) % 8;
                    format!("-tray-sync-{frame}")
                } else {
                    steady.to_string()
                };
                if icon != current {
                    current = icon.clone();
                    let handle = handle.clone();
                    runtime().spawn(async move { handle.update(move |t: &mut Tray| t.icon = icon).await });
                }
                glib::ControlFlow::Continue
            });
        }
        let last = RefCell::new(String::new());
        let mut newest: Option<String> = None;
        loop {
            let snapshot = this_.ui.refresh().await;
            if let Some(s) = &snapshot {
                this_.flyout.show(s);
            }
            if let Some(handle) = &handle {
                let (state, message, paused, folders) = match &snapshot {
                    Some(s) => (
                        match s.status.state {
                            State::Paused => "-tray-paused",
                            State::Idle | State::Syncing => "-tray",
                            _ => "-tray-error",
                        },
                        s.status.message.clone(),
                        s.config.paused,
                        s.config.roots.iter().map(|r| r.local_path.clone()).collect(),
                    ),
                    None => ("-tray-error", "Sync service not running".to_string(), false, Vec::new()),
                };
                // Transfers shorter than one refresh still show briefly.
                if let Some(s) = &snapshot {
                    let latest = s.activity.first().map(|a| format!("{}{}{}", a.time, a.action, a.path));
                    let fresh = newest.is_some() && latest.is_some() && newest != latest;
                    newest = latest.or(Some(String::new()));
                    let mut shown = shown.borrow_mut();
                    shown.0 = state;
                    if s.status.state == State::Syncing || fresh {
                        shown.1 = Instant::now() + Duration::from_millis(2500);
                    }
                }
                let key = format!("{message}{paused}{folders:?}");
                if *last.borrow() != key {
                    *last.borrow_mut() = key;
                    let handle = handle.clone();
                    let _ = runtime()
                        .spawn(async move {
                            handle
                                .update(move |t: &mut Tray| {
                                    t.message = message;
                                    t.paused = paused;
                                    t.folders = folders;
                                })
                                .await;
                        })
                        .await;
                }
            }
            glib::timeout_future_seconds(1).await;
        }
    });
    if visible {
        this.ui.window.present();
    }
    this
}

fn main() -> glib::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version") {
        println!("gdrive {}", env!("CARGO_PKG_VERSION"));
        return glib::ExitCode::SUCCESS;
    }
    let background = args.iter().any(|a| a == "--background");
    let open_flyout = args.iter().any(|a| a == "--flyout");
    let add = args
        .iter()
        .position(|a| a == "--add")
        .and_then(|i| args.get(i + 1))
        .and_then(|p| std::path::absolute(p).ok())
        .and_then(|p| p.to_str().map(String::from));
    let app = adw::Application::builder()
        .application_id(gds_core::APP_ID)
        .flags(gio::ApplicationFlags::FLAGS_NONE)
        .build();
    let instance: Rc<RefCell<Option<Rc<App>>>> = Rc::default();

    // An action, so that a second launch can pass the folder to the first.
    let add_action = gio::SimpleAction::new("add", Some(glib::VariantTy::STRING));
    let running = instance.clone();
    add_action.connect_activate(move |_, path| {
        let app = running.borrow().clone();
        if let (Some(app), Some(path)) = (app, path.and_then(|p| p.str())) {
            app.ui.window.present();
            dialogs::options(&app.ui, path.into());
        }
    });
    app.add_action(&add_action);
    let flyout_action = gio::SimpleAction::new("flyout", None);
    let running = instance.clone();
    flyout_action.connect_activate(move |_, _| {
        if let Some(app) = running.borrow().clone() {
            app.flyout.present();
        }
    });
    app.add_action(&flyout_action);

    let running = instance.clone();
    app.connect_activate(move |app| {
        let existing = running.borrow().clone();
        match existing {
            // Launched again: bring the window forward.
            Some(started) => started.ui.window.present(),
            None => *running.borrow_mut() = Some(start(app, !background && !open_flyout)),
        }
    });
    if let Some(path) = add {
        if app.register(gio::Cancellable::NONE).is_err() {
            return glib::ExitCode::FAILURE;
        }
        if app.is_remote() {
            app.activate_action("add", Some(&path.to_variant()));
            return glib::ExitCode::SUCCESS;
        }
        let once = RefCell::new(Some(path));
        app.connect_activate(move |app| {
            if let Some(path) = once.borrow_mut().take() {
                app.activate_action("add", Some(&path.to_variant()));
            }
        });
    }
    if open_flyout {
        if app.register(gio::Cancellable::NONE).is_err() {
            return glib::ExitCode::FAILURE;
        }
        if app.is_remote() {
            app.activate_action("flyout", None);
            return glib::ExitCode::SUCCESS;
        }
        app.connect_activate(|app| app.activate_action("flyout", None));
    }
    app.run_with_args::<&str>(&[])
}
