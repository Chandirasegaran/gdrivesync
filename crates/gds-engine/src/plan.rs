//! The pure three-way planner: local state, Drive state and the last synced
//! state (base) in, a list of actions out. No I/O.

use std::collections::{BTreeMap, HashMap};

use gds_core::config::SyncMode;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Local {
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ns: i64,
    pub inode: u64,
    pub md5: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Remote {
    pub id: String,
    pub is_dir: bool,
    pub md5: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Base {
    pub file_id: String,
    pub is_dir: bool,
    pub md5: Option<String>,
    pub size: u64,
    pub mtime_ns: i64,
    pub inode: u64,
}

/// Paths are relative to the folder root, '/'-separated.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    MkdirRemote { path: String },
    MkdirLocal { path: String, id: String },
    MoveRemote { from: String, to: String, id: String },
    MoveLocal { from: String, to: String },
    Upload { path: String, id: Option<String> },
    Download { path: String, id: String },
    Conflict { path: String, id: String },
    /// Record that both sides already agree.
    Link { path: String, id: String },
    Forget { path: String },
    TrashRemote { path: String, id: String, is_dir: bool },
    TrashLocal { path: String, is_dir: bool },
    /// Cannot be synced; shown to the user.
    Problem { path: String, detail: String },
}

impl Action {
    pub fn path(&self) -> &str {
        match self {
            Action::MoveRemote { to, .. } | Action::MoveLocal { to, .. } => to,
            Action::MkdirRemote { path }
            | Action::MkdirLocal { path, .. }
            | Action::Upload { path, .. }
            | Action::Download { path, .. }
            | Action::Conflict { path, .. }
            | Action::Link { path, .. }
            | Action::Forget { path }
            | Action::TrashRemote { path, .. }
            | Action::TrashLocal { path, .. }
            | Action::Problem { path, .. } => path,
        }
    }

    pub fn is_delete(&self) -> bool {
        matches!(self, Action::TrashRemote { .. } | Action::TrashLocal { .. })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub mode: SyncMode,
    /// Backup mode only: mirror local deletions to Drive.
    pub propagate_deletes: bool,
}

#[derive(Debug, Default)]
pub struct Plan {
    /// Folder creations and moves (ordered), then transfers, then deletions (deepest first).
    pub actions: Vec<Action>,
}

fn depth(path: &str) -> usize {
    path.matches('/').count()
}

pub fn under(path: &str, dir: &str) -> bool {
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

/// Renames `from` and everything below it.
fn rekey<V>(map: &mut BTreeMap<String, V>, from: &str, to: &str) {
    let keys: Vec<String> = map.keys().filter(|k| *k == from || under(k, from)).cloned().collect();
    let moved: Vec<(String, V)> = keys
        .into_iter()
        .filter_map(|k| map.remove(&k).map(|v| (format!("{to}{}", &k[from.len()..]), v)))
        .collect();
    map.extend(moved);
}

fn detect_local_moves(
    local: &BTreeMap<String, Local>,
    remote: &mut BTreeMap<String, Remote>,
    base: &mut BTreeMap<String, Base>,
    out: &mut Vec<Action>,
) {
    let mut by_inode: HashMap<u64, &str> = HashMap::new();
    for (path, l) in local {
        if l.inode != 0 && !base.contains_key(path) {
            by_inode.insert(l.inode, path);
        }
    }
    loop {
        let found = base.iter().find_map(|(from, b)| {
            if local.contains_key(from) {
                return None;
            }
            let to = *by_inode.get(&b.inode)?;
            let l = &local[to];
            let same_content = l.is_dir
                || (l.size == b.size && l.mtime_ns == b.mtime_ns)
                || (l.md5.is_some() && l.md5 == b.md5);
            let remote_in_place = remote.get(from).is_some_and(|r| r.id == b.file_id);
            (l.is_dir == b.is_dir && same_content && remote_in_place && !remote.contains_key(to) && !base.contains_key(to))
                .then(|| (from.clone(), to.to_string(), b.file_id.clone()))
        });
        let Some((from, to, id)) = found else { break };
        rekey(base, &from, &to);
        rekey(remote, &from, &to);
        out.push(Action::MoveRemote { from, to, id });
    }
}

fn detect_remote_moves(
    local: &mut BTreeMap<String, Local>,
    remote: &BTreeMap<String, Remote>,
    base: &mut BTreeMap<String, Base>,
    out: &mut Vec<Action>,
) {
    let by_id: HashMap<&str, &str> = remote.iter().map(|(p, r)| (r.id.as_str(), p.as_str())).collect();
    loop {
        let found = base.iter().find_map(|(from, b)| {
            let to = *by_id.get(b.file_id.as_str())?;
            let l = local.get(from)?;
            (to != from && l.is_dir == b.is_dir && !local.contains_key(to) && !base.contains_key(to))
                .then(|| (from.clone(), to.to_string()))
        });
        let Some((from, to)) = found else { break };
        rekey(base, &from, &to);
        rekey(local, &from, &to);
        out.push(Action::MoveLocal { from, to });
    }
}

fn decide(path: &str, l: Option<&Local>, r: Option<&Remote>, b: Option<&Base>, opt: Options) -> Option<Action> {
    let two_way = opt.mode == SyncMode::TwoWay;
    let path = path.to_string();
    let create_remote = |l: &Local, path: String| {
        if l.is_dir { Action::MkdirRemote { path } } else { Action::Upload { path, id: None } }
    };
    let create_local = |r: &Remote, path: String| {
        if r.is_dir {
            Action::MkdirLocal { path, id: r.id.clone() }
        } else {
            Action::Download { path, id: r.id.clone() }
        }
    };
    let mismatch = |path: String| Action::Problem {
        path,
        detail: "a file and a folder have the same name".into(),
    };
    match (l, r, b) {
        (None, None, None) => None,
        (None, None, Some(_)) => Some(Action::Forget { path }),
        (Some(l), None, None) => Some(create_remote(l, path)),
        (None, Some(r), None) => two_way.then(|| create_local(r, path)),
        (Some(l), Some(r), None) => Some(if l.is_dir != r.is_dir {
            mismatch(path)
        } else if l.is_dir || l.md5 == r.md5 {
            Action::Link { path, id: r.id.clone() }
        } else if two_way {
            Action::Conflict { path, id: r.id.clone() }
        } else {
            Action::Upload { path, id: Some(r.id.clone()) }
        }),
        (None, Some(r), Some(b)) => {
            let remote_same = r.id == b.file_id && (r.is_dir || r.md5 == b.md5);
            if two_way {
                Some(if remote_same {
                    Action::TrashRemote { path, id: r.id.clone(), is_dir: r.is_dir }
                } else {
                    create_local(r, path)
                })
            } else if opt.propagate_deletes && r.id == b.file_id {
                Some(Action::TrashRemote { path, id: r.id.clone(), is_dir: r.is_dir })
            } else {
                Some(Action::Forget { path })
            }
        }
        (Some(l), None, Some(b)) => {
            let local_same = l.is_dir == b.is_dir && (l.is_dir || l.md5 == b.md5);
            Some(if two_way && local_same {
                Action::TrashLocal { path, is_dir: l.is_dir }
            } else {
                create_remote(l, path)
            })
        }
        (Some(l), Some(r), Some(b)) => {
            if l.is_dir != r.is_dir {
                // Replaced here, untouched on Drive: drop the old item first.
                let replaced_here = l.is_dir != b.is_dir && r.id == b.file_id && r.md5 == b.md5;
                return Some(if replaced_here {
                    Action::TrashRemote { path, id: r.id.clone(), is_dir: r.is_dir }
                } else {
                    mismatch(path)
                });
            }
            if l.is_dir {
                return (r.id != b.file_id).then(|| Action::Link { path, id: r.id.clone() });
            }
            let local_changed = l.md5 != b.md5;
            let remote_changed = r.id != b.file_id || r.md5 != b.md5;
            let update = || Action::Upload { path: path.clone(), id: Some(r.id.clone()) };
            match (local_changed, remote_changed) {
                (false, false) => {
                    let touched = l.size != b.size || l.mtime_ns != b.mtime_ns || l.inode != b.inode;
                    touched.then(|| Action::Link { path: path.clone(), id: r.id.clone() })
                }
                (true, false) => Some(update()),
                (false, true) => two_way.then(|| Action::Download { path: path.clone(), id: r.id.clone() }),
                (true, true) if l.md5 == r.md5 => Some(Action::Link { path: path.clone(), id: r.id.clone() }),
                (true, true) if two_way => Some(Action::Conflict { path: path.clone(), id: r.id.clone() }),
                (true, true) => Some(update()),
            }
        }
    }
}

/// A folder is only deleted if nothing below it is new on the other side.
fn keep_busy_folders(actions: &mut [Action]) {
    let new_remote: Vec<String> = actions
        .iter()
        .filter(|a| matches!(a, Action::Download { .. } | Action::MkdirLocal { .. } | Action::Conflict { .. }))
        .map(|a| a.path().to_string())
        .collect();
    let new_local: Vec<String> = actions
        .iter()
        .filter(|a| matches!(a, Action::Upload { .. } | Action::MkdirRemote { .. }))
        .map(|a| a.path().to_string())
        .collect();
    for action in actions.iter_mut() {
        match action {
            Action::TrashRemote { path, id, is_dir: true } if new_remote.iter().any(|p| under(p, path)) => {
                *action = Action::MkdirLocal { path: path.clone(), id: id.clone() };
            }
            Action::TrashLocal { path, is_dir: true } if new_local.iter().any(|p| under(p, path)) => {
                *action = Action::MkdirRemote { path: path.clone() };
            }
            _ => {}
        }
    }
}

pub fn plan(
    mut local: BTreeMap<String, Local>,
    mut remote: BTreeMap<String, Remote>,
    mut base: BTreeMap<String, Base>,
    opt: Options,
) -> Plan {
    let mut moves = Vec::new();
    detect_local_moves(&local, &mut remote, &mut base, &mut moves);
    if opt.mode == SyncMode::TwoWay {
        detect_remote_moves(&mut local, &remote, &mut base, &mut moves);
    }

    let mut paths: Vec<&String> = local.keys().chain(remote.keys()).chain(base.keys()).collect();
    paths.sort_unstable();
    paths.dedup();
    let mut decided: Vec<Action> = paths
        .into_iter()
        .filter_map(|p| decide(p, local.get(p), remote.get(p), base.get(p), opt))
        .collect();
    keep_busy_folders(&mut decided);
    // Nothing can go inside a replaced item until the old one is gone.
    let replaced: Vec<String> = decided
        .iter()
        .filter(|a| matches!(a, Action::TrashRemote { path, .. } if local.contains_key(path)))
        .map(|a| a.path().to_string())
        .collect();
    decided.retain(|a| a.is_delete() || !replaced.iter().any(|dir| under(a.path(), dir)));

    let mut structure = moves;
    let mut transfers = Vec::new();
    let mut deletes = Vec::new();
    for action in decided {
        match action {
            Action::MkdirRemote { .. } | Action::MkdirLocal { .. } => structure.push(action),
            a if a.is_delete() => deletes.push(a),
            a => transfers.push(a),
        }
    }
    // Parents before children; the sort is stable, so move order is kept.
    structure.sort_by_key(|a| depth(a.path()));
    deletes.sort_by_key(|a| std::cmp::Reverse(depth(a.path())));
    structure.extend(transfers);
    structure.extend(deletes);
    Plan { actions: structure }
}

/// True when a plan deletes so much that the user should confirm it.
pub fn is_mass_delete(deletes: usize, tracked: usize, limit: usize) -> bool {
    deletes > limit.max(1) || (deletes >= 10 && deletes * 2 > tracked)
}
