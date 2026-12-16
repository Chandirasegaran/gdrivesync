//! Walks a folder and records what is there.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use gds_core::ignore_rules::IgnoreRules;

use crate::plan::{Base, Local};

#[derive(Debug, Default)]
pub struct Scan {
    pub entries: BTreeMap<String, Local>,
    /// Paths that exist but were not examined. Nothing may be inferred about
    /// them or anything below them, least of all that they were deleted.
    pub skipped: Vec<String>,
    /// Files still being written; scan again shortly.
    pub unsettled: bool,
    /// (path, reason) for things the user should know about.
    pub problems: Vec<(String, String)>,
}

/// `base` supplies cached hashes: a file whose size, mtime and inode are
/// unchanged is not read again. `on_dir` runs before a folder is listed.
pub fn scan(
    root: &Path,
    rules: &IgnoreRules,
    base: &BTreeMap<String, Base>,
    settle: Duration,
    on_dir: &mut (dyn FnMut(&Path) + Send),
) -> std::io::Result<Scan> {
    let mut out = Scan::default();
    on_dir(root);
    // The root itself must be readable, or the whole pass is abandoned.
    let top = std::fs::read_dir(root)?;
    let mut stack = vec![(top, String::new())];
    while let Some((listing, prefix)) = stack.pop() {
        for entry in listing {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    out.skipped.push(prefix.trim_end_matches('/').to_string());
                    out.problems.push((prefix.clone(), format!("cannot list folder: {e}")));
                    break;
                }
            };
            let Some(name) = entry.file_name().to_str().map(String::from) else {
                let shown = format!("{prefix}{}", entry.file_name().to_string_lossy());
                out.problems.push((shown, "name is not valid UTF-8".into()));
                continue;
            };
            let rel = format!("{prefix}{name}");
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    out.problems.push((rel.clone(), e.to_string()));
                    out.skipped.push(rel);
                    continue;
                }
            };
            let kind = meta.file_type();
            if rules.is_ignored(Path::new(&rel), kind.is_dir()) {
                continue;
            }
            // Symlinks are never followed; sockets and pipes have no content.
            if !kind.is_dir() && !kind.is_file() {
                out.skipped.push(rel);
                continue;
            }
            let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
            let mut local = Local {
                is_dir: kind.is_dir(),
                size: if kind.is_dir() { 0 } else { meta.len() },
                mtime_ns,
                inode: meta.ino(),
                md5: None,
            };
            if kind.is_dir() {
                on_dir(&entry.path());
                match std::fs::read_dir(entry.path()) {
                    Ok(children) => stack.push((children, format!("{rel}/"))),
                    Err(e) => {
                        out.problems.push((rel.clone(), format!("cannot read folder: {e}")));
                        out.skipped.push(rel);
                        continue;
                    }
                }
            } else {
                if rules.too_large(local.size) {
                    out.skipped.push(rel);
                    continue;
                }
                let cached = base.get(&rel).filter(|b| {
                    !b.is_dir && b.size == local.size && b.mtime_ns == local.mtime_ns && b.inode == local.inode
                });
                if let Some(b) = cached {
                    local.md5 = b.md5.clone();
                } else {
                    let age = SystemTime::now()
                        .duration_since(meta.modified()?)
                        .unwrap_or(Duration::MAX);
                    if age < settle {
                        out.unsettled = true;
                        out.skipped.push(rel);
                        continue;
                    }
                    match gds_core::md5_file(&entry.path()) {
                        Ok(md5) => local.md5 = Some(md5),
                        Err(e) => {
                            out.problems.push((rel.clone(), format!("cannot read: {e}")));
                            out.skipped.push(rel);
                            continue;
                        }
                    }
                }
            }
            out.entries.insert(rel, local);
        }
    }
    Ok(out)
}
