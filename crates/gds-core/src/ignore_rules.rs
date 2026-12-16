//! Layered gitignore-style exclusion rules.
//!
//! Order (later wins): global patterns, folder patterns, then per-directory
//! `.gitignore` (optional) and `.gdriveignore` files, deeper directories last.
//! Built-in noise patterns always apply. A file below an excluded folder is
//! excluded, as in git.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::config::{Config, RootConfig};

pub const BUILTIN_EXCLUDES: &[&str] = &[
    ".gdrive-sync/", "*.gdsync-tmp", "*.gdoc.desktop", "*.gsheet.desktop", "*.gslides.desktop",
    "*.glink.desktop", "*~", ".*.swp", ".*.swx", ".~lock.*#", "~$*", ".goutputstream-*", "*.part",
    "*.crdownload", ".Trash-*/", ".directory",
];

pub struct IgnoreRules {
    root: PathBuf,
    builtin: Gitignore,
    base: Gitignore,
    use_gitignore: bool,
    include_hidden: bool,
    max_bytes: Option<u64>,
    per_dir: Mutex<HashMap<PathBuf, Option<Gitignore>>>,
}

fn build<'a>(root: &Path, lines: impl Iterator<Item = &'a str>) -> Gitignore {
    let mut b = GitignoreBuilder::new(root);
    for line in lines {
        // An invalid pattern is skipped rather than disabling every rule.
        let _ = b.add_line(None, line);
    }
    b.build().unwrap_or_else(|_| Gitignore::empty())
}

impl IgnoreRules {
    pub fn new(config: &Config, root: &RootConfig) -> Self {
        let path = &root.local_path;
        Self {
            root: path.clone(),
            builtin: build(path, BUILTIN_EXCLUDES.iter().copied()),
            base: build(path, config.global_ignore.iter().chain(&root.ignore).map(String::as_str)),
            use_gitignore: root.use_gitignore,
            include_hidden: root.include_hidden,
            max_bytes: root.max_file_mb.map(|m| m * 1024 * 1024),
            per_dir: Mutex::new(HashMap::new()),
        }
    }

    /// Forget cached per-directory ignore files.
    pub fn refresh(&self) {
        self.per_dir.lock().unwrap().clear();
    }

    pub fn too_large(&self, size: u64) -> bool {
        self.max_bytes.is_some_and(|max| size > max)
    }

    fn dir_file(&self, dir: &Path) -> Option<Gitignore> {
        let mut cache = self.per_dir.lock().unwrap();
        cache
            .entry(dir.to_path_buf())
            .or_insert_with(|| {
                let mut names = Vec::new();
                if self.use_gitignore {
                    names.push(".gitignore");
                }
                names.push(".gdriveignore");
                let mut b = GitignoreBuilder::new(dir);
                let mut any = false;
                for name in names {
                    let file = dir.join(name);
                    if file.is_file() {
                        any = true;
                        let _ = b.add(file);
                    }
                }
                if any { b.build().ok() } else { None }
            })
            .clone()
    }

    fn entry_ignored(&self, rel: &Path, is_dir: bool) -> bool {
        let full = self.root.join(rel);
        if self.builtin.matched(&full, is_dir).is_ignore() {
            return true;
        }
        let hidden = rel
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(b"."));
        if hidden && !self.include_hidden {
            return true;
        }
        // Deepest ignore file first.
        let mut dir = full.parent();
        while let Some(d) = dir {
            if let Some(rules) = self.dir_file(d) {
                let m = rules.matched(&full, is_dir);
                if m.is_ignore() {
                    return true;
                }
                if m.is_whitelist() {
                    return false;
                }
            }
            if d == self.root {
                break;
            }
            dir = d.parent();
        }
        self.base.matched(&full, is_dir).is_ignore()
    }

    /// `rel` is relative to the folder root.
    pub fn is_ignored(&self, rel: &Path, is_dir: bool) -> bool {
        let mut prefix = PathBuf::new();
        let mut parts = rel.components().peekable();
        while let Some(part) = parts.next() {
            prefix.push(part);
            let dir = parts.peek().is_some() || is_dir;
            if self.entry_ignored(&prefix, dir) {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(dir: &Path, patterns: &[&str], hidden: bool) -> IgnoreRules {
        let root = RootConfig {
            local_path: dir.to_path_buf(),
            ignore: patterns.iter().map(|s| s.to_string()).collect(),
            include_hidden: hidden,
            ..Default::default()
        };
        IgnoreRules::new(&Config::default(), &root)
    }

    #[test]
    fn layers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/.gdriveignore"), "secret*\n!keep.log\n").unwrap();
        let r = rules(dir.path(), &["*.log", "/build/"], true);
        let ig = |p: &str, d: bool| r.is_ignored(Path::new(p), d);
        assert!(ig("a.log", false));
        assert!(ig("node_modules/x/y.js", false), "global preset");
        assert!(ig("build/out.bin", false));
        assert!(!ig("sub/build/out.bin", false), "anchored pattern");
        assert!(ig("sub/secret.txt", false));
        assert!(!ig("secret.txt", false), "ignore file only covers its folder");
        assert!(!ig("sub/keep.log", false), "negation in ignore file wins");
        assert!(ig(".gdrive-sync/root-id", false));
        assert!(ig("notes.txt~", false));
        assert!(!ig(".env", false));
        assert!(rules(dir.path(), &[], false).is_ignored(Path::new(".env"), false));
    }
}
