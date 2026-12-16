//! Machine state in SQLite: the synced base, the Drive mirror, the change
//! cursor, activity, issues and retry timers.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use gds_core::now_secs;
use gds_core::status::{Activity, Issue};
use gds_drive::RemoteFile;
use rusqlite::{Connection, OptionalExtension, params};

use crate::plan::Base;
use crate::remote::Mirror;

pub struct Db(Mutex<Connection>);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS base(root TEXT, path TEXT, file_id TEXT NOT NULL, is_dir INTEGER NOT NULL,
  md5 TEXT, size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, inode INTEGER NOT NULL, PRIMARY KEY(root, path));
CREATE TABLE IF NOT EXISTS remote(id TEXT PRIMARY KEY, parent TEXT, name TEXT NOT NULL, mime TEXT NOT NULL,
  md5 TEXT, size INTEGER NOT NULL, modified TEXT NOT NULL, created TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS activity(id INTEGER PRIMARY KEY, time INTEGER, root TEXT, action TEXT, path TEXT, detail TEXT);
CREATE TABLE IF NOT EXISTS issues(id INTEGER PRIMARY KEY, root TEXT, kind TEXT, path TEXT, detail TEXT,
  time INTEGER, UNIQUE(root, kind, path));
CREATE TABLE IF NOT EXISTS retry(root TEXT, path TEXT, attempts INTEGER, next_at INTEGER, PRIMARY KEY(root, path));
";

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if let Some(dir) = path.parent() {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        let conn = Connection::open(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self(Mutex::new(conn)))
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT v FROM kv WHERE k=?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.conn()
            .execute("INSERT OR REPLACE INTO kv VALUES(?1,?2)", [key, value])?;
        Ok(())
    }

    pub fn base(&self, root: &str) -> Result<BTreeMap<String, Base>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT path,file_id,is_dir,md5,size,mtime_ns,inode FROM base WHERE root=?1")?;
        let rows = stmt.query_map([root], |r| {
            Ok((
                r.get(0)?,
                Base {
                    file_id: r.get(1)?,
                    is_dir: r.get(2)?,
                    md5: r.get(3)?,
                    size: r.get::<_, i64>(4)? as u64,
                    mtime_ns: r.get(5)?,
                    inode: r.get::<_, i64>(6)? as u64,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn put_base(&self, root: &str, path: &str, b: &Base) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO base VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![root, path, b.file_id, b.is_dir, b.md5, b.size as i64, b.mtime_ns, b.inode as i64],
        )?;
        Ok(())
    }

    pub fn delete_base(&self, root: &str, path: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM base WHERE root=?1 AND path=?2", [root, path])?;
        Ok(())
    }

    /// Renames a base entry and everything below it.
    pub fn move_base(&self, root: &str, from: &str, to: &str) -> Result<()> {
        // substr/length count characters, so this is safe for any name.
        self.conn().execute(
            "UPDATE OR REPLACE base SET path = ?3 || substr(path, length(?2) + 1)
             WHERE root=?1 AND (path=?2 OR substr(path, 1, length(?2) + 1) = ?2 || '/')",
            [root, from, to],
        )?;
        Ok(())
    }

    pub fn forget_root(&self, root: &str) -> Result<()> {
        let conn = self.conn();
        for table in ["base", "issues", "retry"] {
            conn.execute(&format!("DELETE FROM {table} WHERE root=?1"), [root])?;
        }
        conn.execute("DELETE FROM kv WHERE k=?1", [format!("listed:{root}")])?;
        Ok(())
    }

    /// Drops everything tied to the signed-in account.
    pub fn reset(&self) -> Result<()> {
        self.conn().execute_batch(
            "DELETE FROM base; DELETE FROM remote; DELETE FROM kv; DELETE FROM activity; DELETE FROM issues; DELETE FROM retry;",
        )?;
        Ok(())
    }

    pub fn clear_mirror(&self) -> Result<()> {
        self.conn().execute("DELETE FROM remote", [])?;
        Ok(())
    }

    pub fn mirror(&self) -> Result<Mirror> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id,parent,name,mime,md5,size,modified,created FROM remote")?;
        let rows = stmt.query_map([], |r| {
            Ok(RemoteFile {
                id: r.get(0)?,
                parent: r.get(1)?,
                name: r.get(2)?,
                mime_type: r.get(3)?,
                md5: r.get(4)?,
                size: r.get::<_, i64>(5)? as u64,
                modified: r.get(6)?,
                created: r.get(7)?,
                trashed: false,
            })
        })?;
        Ok(rows
            .map(|r| r.map(|f| (f.id.clone(), f)))
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn update_mirror(&self, upsert: &[RemoteFile], remove: &[String]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for id in remove {
            tx.execute("DELETE FROM remote WHERE id=?1", [id])?;
        }
        for f in upsert {
            tx.execute(
                "INSERT OR REPLACE INTO remote VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                params![f.id, f.parent, f.name, f.mime_type, f.md5, f.size as i64, f.modified, f.created],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn log(&self, root: &str, action: &str, path: &str, detail: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO activity(time,root,action,path,detail) VALUES(?1,?2,?3,?4,?5)",
            params![now_secs(), root, action, path, detail],
        )?;
        conn.execute("DELETE FROM activity WHERE id <= ?1 - 20000", [conn.last_insert_rowid()])?;
        Ok(())
    }

    pub fn activity(&self, limit: usize) -> Result<Vec<Activity>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT time,action,path,detail FROM activity ORDER BY id DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(Activity { time: r.get(0)?, action: r.get(1)?, path: r.get(2)?, detail: r.get(3)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn raise_issue(&self, root: &str, kind: &str, path: &str, detail: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO issues(root,kind,path,detail,time) VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(root,kind,path) DO UPDATE SET detail=?4",
            params![root, kind, path, detail, now_secs()],
        )?;
        Ok(())
    }

    pub fn clear_issue(&self, root: &str, kind: &str, path: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM issues WHERE root=?1 AND kind=?2 AND path=?3",
            [root, kind, path],
        )?;
        Ok(())
    }

    pub fn issues(&self) -> Result<Vec<Issue>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id,root,kind,path,detail,time FROM issues ORDER BY id DESC LIMIT 500")?;
        let rows = stmt.query_map([], |r| {
            Ok(Issue {
                id: r.get(0)?,
                root_id: r.get(1)?,
                kind: r.get(2)?,
                path: r.get(3)?,
                detail: r.get(4)?,
                time: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn dismiss_issue(&self, id: i64) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM retry WHERE (root,path) IN (SELECT root,path FROM issues WHERE id=?1)",
            [id],
        )?;
        conn.execute("DELETE FROM issues WHERE id=?1", [id])?;
        Ok(())
    }

    /// Paths that failed recently and are not due for another try.
    pub fn waiting(&self, root: &str) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT path FROM retry WHERE root=?1 AND next_at > ?2")?;
        let rows = stmt.query_map(params![root, now_secs()], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Records a failure and returns how many there have been.
    pub fn failed(&self, root: &str, path: &str) -> Result<u32> {
        let conn = self.conn();
        let attempts: u32 = conn
            .query_row("SELECT attempts FROM retry WHERE root=?1 AND path=?2", [root, path], |r| r.get(0))
            .optional()?
            .unwrap_or(0)
            + 1;
        let delay = (30i64 << attempts.min(7)).min(3600);
        conn.execute(
            "INSERT OR REPLACE INTO retry VALUES(?1,?2,?3,?4)",
            params![root, path, attempts, now_secs() + delay],
        )?;
        Ok(attempts)
    }

    pub fn succeeded(&self, root: &str, path: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM retry WHERE root=?1 AND path=?2", [root, path])?;
        Ok(())
    }
}
