//! A local mirror of the tracked parts of Drive, kept current by the change feed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use gds_core::ignore_rules::IgnoreRules;
use gds_drive::{Change, DriveApi, RemoteFile};

use crate::plan::Remote;

pub type Mirror = HashMap<String, RemoteFile>;

/// Everything below `folder`, breadth first.
pub async fn list_subtree(api: &dyn DriveApi, folder: &str) -> gds_drive::Result<Vec<RemoteFile>> {
    let mut queue = vec![folder.to_string()];
    let mut seen: HashSet<String> = queue.iter().cloned().collect();
    let mut all = Vec::new();
    while let Some(parent) = queue.pop() {
        for mut file in api.list_children(&parent).await? {
            file.parent = Some(parent.clone());
            if file.is_folder() && seen.insert(file.id.clone()) {
                queue.push(file.id.clone());
            }
            all.push(file);
        }
    }
    Ok(all)
}

/// Applies changes to the mirror. Returns (upserted, removed ids, folders that
/// appeared and whose contents still need listing).
pub fn apply_changes(
    mirror: &Mirror,
    roots: &[String],
    changes: Vec<Change>,
) -> (Vec<RemoteFile>, Vec<String>, Vec<String>) {
    // The last change to a file wins.
    let mut latest: HashMap<String, Option<RemoteFile>> = HashMap::new();
    for c in changes {
        latest.insert(c.file_id, c.file);
    }
    let mut removed = Vec::new();
    let mut pending = Vec::new();
    for (id, file) in latest {
        match file {
            Some(f) if !f.trashed => pending.push(f),
            _ => removed.push(id),
        }
    }
    let mut tracked: HashSet<&str> = mirror.keys().map(String::as_str).chain(roots.iter().map(String::as_str)).collect();
    for id in &removed {
        tracked.remove(id.as_str());
    }
    let mut tracked: HashSet<String> = tracked.into_iter().map(String::from).collect();
    let mut upserted = Vec::new();
    let mut new_folders = Vec::new();
    // Children may be reported before their parents.
    loop {
        let (inside, outside): (Vec<RemoteFile>, Vec<RemoteFile>) = pending
            .into_iter()
            .partition(|f| f.parent.as_ref().is_some_and(|p| tracked.contains(p)) || roots.contains(&f.id));
        pending = outside;
        if inside.is_empty() {
            break;
        }
        for f in inside {
            if f.is_folder() && !mirror.contains_key(&f.id) && !roots.contains(&f.id) {
                new_folders.push(f.id.clone());
            }
            tracked.insert(f.id.clone());
            upserted.push(f);
        }
    }
    // Whatever is left was moved outside every tracked folder.
    removed.extend(pending.into_iter().map(|f| f.id));
    (upserted, removed, new_folders)
}

/// A Google Doc and friends, which are represented by a link file.
#[derive(Debug, Clone)]
pub struct NativeDoc {
    /// Relative path of the link file.
    pub path: String,
    pub url: String,
}

#[derive(Debug, Default)]
pub struct Tree {
    pub entries: BTreeMap<String, Remote>,
    pub docs: Vec<NativeDoc>,
}

/// The local file name for a Drive name, or `None` if it can't exist on disk.
pub fn local_name(name: &str) -> Option<String> {
    let name = name.replace('/', "\u{2215}");
    let usable = !matches!(name.as_str(), "" | "." | "..") && !name.contains('\0') && name.len() <= 255;
    usable.then_some(name)
}

pub fn drive_name(local: &str) -> String {
    local.replace('\u{2215}', "/")
}

/// Drive allows several files of one name in a folder; later ones get a suffix.
fn suffixed(name: &str, id: &str) -> String {
    let tag: String = id.chars().rev().take(6).collect();
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{} [{tag}]{}", &name[..dot], &name[dot..]),
        _ => format!("{name} [{tag}]"),
    }
}

fn doc_link(file: &RemoteFile, name: &str) -> (String, String) {
    let (ext, url) = match file.mime_type.rsplit('.').next() {
        Some("document") => ("gdoc", format!("https://docs.google.com/document/d/{}", file.id)),
        Some("spreadsheet") => ("gsheet", format!("https://docs.google.com/spreadsheets/d/{}", file.id)),
        Some("presentation") => ("gslides", format!("https://docs.google.com/presentation/d/{}", file.id)),
        _ => ("glink", format!("https://drive.google.com/open?id={}", file.id)),
    };
    (format!("{name}.{ext}.desktop"), url)
}

/// The mirror below `folder` as relative paths, with exclusions applied.
pub fn tree(mirror: &Mirror, folder: &str, rules: &IgnoreRules) -> Tree {
    let mut children: HashMap<&str, Vec<&RemoteFile>> = HashMap::new();
    for f in mirror.values() {
        if let Some(parent) = &f.parent {
            children.entry(parent).or_default().push(f);
        }
    }
    let mut out = Tree::default();
    let mut queue = vec![(folder.to_string(), String::new())];
    while let Some((parent, prefix)) = queue.pop() {
        let Some(mut files) = children.remove(parent.as_str()) else { continue };
        files.sort_by(|a, b| (&a.created, &a.id).cmp(&(&b.created, &b.id)));
        let mut used: HashSet<String> = HashSet::new();
        for f in files {
            let Some(mut name) = local_name(&f.name) else { continue };
            if f.is_native() {
                let (file_name, url) = doc_link(f, &name);
                out.docs.push(NativeDoc { path: format!("{prefix}{file_name}"), url });
                continue;
            }
            if !used.insert(name.clone()) {
                name = suffixed(&name, &f.id);
                used.insert(name.clone());
            }
            let path = format!("{prefix}{name}");
            if rules.is_ignored(Path::new(&path), f.is_folder()) || rules.too_large(f.size) {
                continue;
            }
            if f.is_folder() {
                queue.push((f.id.clone(), format!("{path}/")));
            }
            out.entries.insert(path, Remote { id: f.id.clone(), is_dir: f.is_folder(), md5: f.md5.clone() });
        }
    }
    out
}
