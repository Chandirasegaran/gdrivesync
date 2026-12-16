use adw::prelude::*;
use gtk::glib;

pub fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024.0 {
            return if unit == "B" { format!("{bytes} B") } else { format!("{value:.1} {unit}") };
        }
        value /= 1024.0;
    }
    format!("{value:.1} TB")
}

pub fn ago(time: i64) -> String {
    let secs = (gds_core::now_secs() - time).max(0);
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86400 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86400),
    }
}

/// An action row with plain text (file names may contain markup characters).
pub fn row(title: &str, subtitle: &str) -> adw::ActionRow {
    let row = adw::ActionRow::new();
    row.set_use_markup(false);
    row.set_title(title);
    row.set_subtitle(subtitle);
    row
}

pub fn button(label: &str, on_click: impl Fn() + 'static) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    button.set_valign(gtk::Align::Center);
    button.connect_clicked(move |_| on_click());
    button
}

/// A multi-line editor for exclusion patterns, one per line.
pub fn pattern_editor(patterns: &[String]) -> (gtk::Frame, gtk::TextView) {
    let view = gtk::TextView::builder()
        .monospace(true)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    view.buffer().set_text(&patterns.join("\n"));
    let scroll = gtk::ScrolledWindow::builder().min_content_height(140).child(&view).build();
    (gtk::Frame::builder().child(&scroll).build(), view)
}

pub fn patterns(view: &gtk::TextView) -> Vec<String> {
    let buffer = view.buffer();
    buffer
        .text(&buffer.start_iter(), &buffer.end_iter(), false)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

/// A dialog with a title bar, scrolling content and one suggested action.
pub fn dialog(title: &str, content: &impl IsA<gtk::Widget>, action: &str) -> (adw::Dialog, gtk::Button) {
    let confirm = gtk::Button::with_label(action);
    confirm.add_css_class("suggested-action");
    let header = adw::HeaderBar::new();
    header.pack_end(&confirm);
    let clamp = gtk::Box::new(gtk::Orientation::Vertical, 0);
    clamp.set_margin_start(18);
    clamp.set_margin_end(18);
    clamp.set_margin_top(12);
    clamp.set_margin_bottom(18);
    clamp.append(content);
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .child(&clamp)
        .build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&scroll));
    let dialog = adw::Dialog::builder().title(title).content_width(520).child(&view).build();
    (dialog, confirm)
}

pub fn open_uri(uri: &str, parent: Option<&gtk::Window>) {
    gtk::UriLauncher::new(uri).launch(parent, gtk::gio::Cancellable::NONE, |result| {
        if let Err(e) = result {
            glib::g_warning!("gdrive", "cannot open link: {e}");
        }
    });
}

pub fn open_folder(path: &std::path::Path, parent: Option<&gtk::Window>) {
    let file = gtk::gio::File::for_path(path);
    gtk::FileLauncher::new(Some(&file)).launch(parent, gtk::gio::Cancellable::NONE, |_| {});
}
