//! Project memory: what agents learn about a project, kept between sessions
//! and handed back to them through their hooks.
//!
//! Layers, cheapest first:
//! * pinned memories and the branch's handoff, at session start;
//! * memories matching what you type, once per session each;
//! * everything else, on request with `pitwall recall`.
//!
//! One SQLite database for every project, with a full-text index. Only the
//! daemon opens it, so there's one writer. A search over 20,000 memories
//! takes under a millisecond, less than starting the hook process that
//! asks for it.

mod context;
pub mod learn;

pub use context::{prompt_context, session_context};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use pitwall_core::now_unix;
use pitwall_core::proto::{Memory, MemoryEdit, MemoryKind, MemoryStatus};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};

/// Longer than this and it's notes, not a memory.
pub const MAX_TEXT: usize = 2000;

const SCHEMA: &str = "
CREATE TABLE memories (
    id INTEGER PRIMARY KEY,
    project TEXT NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    paths TEXT NOT NULL DEFAULT '',
    branch TEXT,
    pinned INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'active',
    source TEXT NOT NULL DEFAULT '',
    commit_id TEXT,
    stale INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    last_used INTEGER NOT NULL DEFAULT 0,
    uses INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX memories_project ON memories(project, status);
CREATE VIRTUAL TABLE memories_fts USING fts5(
    text, paths, content='memories', content_rowid='id',
    tokenize='porter unicode61 remove_diacritics 2'
);
CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN
    INSERT INTO memories_fts(rowid, text, paths) VALUES (new.id, new.text, new.paths);
END;
CREATE TRIGGER memories_ad AFTER DELETE ON memories BEGIN
    INSERT INTO memories_fts(memories_fts, rowid, text, paths)
        VALUES ('delete', old.id, old.text, old.paths);
END;
CREATE TRIGGER memories_au AFTER UPDATE OF text, paths ON memories BEGIN
    INSERT INTO memories_fts(memories_fts, rowid, text, paths)
        VALUES ('delete', old.id, old.text, old.paths);
    INSERT INTO memories_fts(rowid, text, paths) VALUES (new.id, new.text, new.paths);
END;
CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    transcript TEXT NOT NULL,
    read_to INTEGER NOT NULL DEFAULT 0,
    updated INTEGER NOT NULL
);
";

const COLS: &str = "id, project, kind, text, paths, branch, pinned, status, source, stale, \
                    created, updated, last_used, uses";

/// A memory to store, worked out from a draft or learned from a session.
pub struct New {
    pub project: String,
    pub kind: MemoryKind,
    pub text: String,
    pub paths: Vec<String>,
    pub branch: Option<String>,
    pub pinned: bool,
    pub status: MemoryStatus,
    pub source: String,
    /// HEAD when it was written, to tell later whether its files changed.
    pub commit: Option<String>,
}

pub struct Hit {
    pub memory: Memory,
    pub score: f64,
    /// How many of the query's words it has.
    pub matched: usize,
}

pub struct Store {
    db: Mutex<Connection>,
    /// When each project's memories were last checked against git.
    checked: Mutex<HashMap<String, Instant>>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let db = Connection::open(path)?;
        // What agents learned about your projects is yours alone, like the
        // socket. SQLite gives its -wal and -shm files the same mode.
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        // WAL: a reader never waits for the writer. NORMAL is still safe
        // against corruption; a crash can lose only the last moment's write.
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.busy_timeout(Duration::from_secs(5))?;
        Store::setup(db)
    }

    #[cfg(test)]
    pub fn in_memory() -> Store {
        Store::setup(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn setup(db: Connection) -> Result<Store> {
        let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        match version {
            0 => {
                db.execute_batch(&format!("BEGIN; {SCHEMA} PRAGMA user_version = 1; COMMIT;"))?;
            }
            1 => {}
            v => bail!("memory.db is from a newer pitwall (schema {v})"),
        }
        Ok(Store {
            db: Mutex::new(db),
            checked: Mutex::new(HashMap::new()),
        })
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        // A panic while holding it leaves nothing half-done: every write is
        // one statement or a transaction.
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, id: i64) -> Result<Option<Memory>> {
        Ok(self
            .db()
            .query_row(
                &format!("SELECT {COLS} FROM memories WHERE id = ?1"),
                [id],
                row_memory,
            )
            .optional()?)
    }

    /// Store a memory, or return the one that already says the same thing
    /// (true). A handoff replaces the branch's last one.
    pub fn add(&self, n: New) -> Result<(Memory, bool)> {
        let text = n.text.trim();
        if text.is_empty() {
            bail!("nothing to remember");
        }
        if text.chars().count() > MAX_TEXT {
            bail!("keep a memory to one fact, under {MAX_TEXT} characters");
        }
        let now = now_unix();
        let paths = n.paths.join("\n");
        if n.kind == MemoryKind::Handoff {
            let db = self.db();
            let old: Option<i64> = db
                .query_row(
                    "SELECT id FROM memories WHERE project = ?1 AND kind = 'handoff' \
                     AND branch IS ?2",
                    params![n.project, n.branch],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = old {
                db.execute(
                    "UPDATE memories SET text = ?2, paths = ?3, source = ?4, commit_id = ?5, \
                     stale = 0, status = 'active', updated = ?6 WHERE id = ?1",
                    params![id, text, paths, n.source, n.commit, now],
                )?;
                drop(db);
                return Ok((self.get(id)?.ok_or_else(|| anyhow!("lost #{id}"))?, false));
            }
        } else if let Some(same) = self.same_as(&n.project, text)? {
            // Said again: it's still true, and if you or an agent said it,
            // it needs no review.
            let mut paths: Vec<String> = same.paths.clone();
            for p in &n.paths {
                if !paths.contains(p) {
                    paths.push(p.clone());
                }
            }
            let status = if same.status == MemoryStatus::Candidate {
                n.status
            } else {
                same.status
            };
            self.db().execute(
                "UPDATE memories SET paths = ?2, status = ?3, pinned = MAX(pinned, ?4), \
                 updated = ?5 WHERE id = ?1",
                params![same.id, paths.join("\n"), status.label(), n.pinned, now],
            )?;
            return Ok((
                self.get(same.id)?
                    .ok_or_else(|| anyhow!("lost #{}", same.id))?,
                true,
            ));
        }
        let id = {
            let db = self.db();
            db.execute(
                "INSERT INTO memories (project, kind, text, paths, branch, pinned, status, \
                 source, commit_id, created, updated) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
                params![
                    n.project,
                    n.kind.label(),
                    text,
                    paths,
                    n.branch,
                    n.pinned,
                    n.status.label(),
                    n.source,
                    n.commit,
                    now
                ],
            )?;
            db.last_insert_rowid()
        };
        Ok((self.get(id)?.ok_or_else(|| anyhow!("lost #{id}"))?, false))
    }

    /// A memory in the project that says nearly the same: most of their words
    /// in common, either way round.
    fn same_as(&self, project: &str, text: &str) -> Result<Option<Memory>> {
        let mine: HashSet<String> = terms(text).into_iter().map(|t| stem(&t)).collect();
        if mine.is_empty() {
            return Ok(None);
        }
        let hits = self.search(
            &[project.to_string()],
            text,
            8,
            &[MemoryStatus::Active, MemoryStatus::Candidate],
        )?;
        Ok(hits
            .into_iter()
            .map(|h| h.memory)
            .filter(|m| m.kind != MemoryKind::Handoff)
            .find(|m| {
                let theirs: HashSet<String> =
                    terms(&m.text).into_iter().map(|t| stem(&t)).collect();
                let common = mine.intersection(&theirs).count() as f64;
                let union = mine.union(&theirs).count() as f64;
                union > 0.0 && common / union >= 0.75
            }))
    }

    pub fn edit(&self, id: i64, e: &MemoryEdit, head: Option<String>) -> Result<Memory> {
        let old = self.get(id)?.ok_or_else(|| anyhow!("no memory #{id}"))?;
        let text = match &e.text {
            Some(t) if t.trim().is_empty() => bail!("a memory can't be empty; forget it instead"),
            Some(t) if t.trim().chars().count() > MAX_TEXT => {
                bail!("keep a memory to one fact, under {MAX_TEXT} characters")
            }
            Some(t) => t.trim().to_string(),
            None => old.text.clone(),
        };
        // Rewritten or confirmed: it's true of the project as it is now.
        let checked = e.confirm || e.text.is_some();
        let db = self.db();
        db.execute(
            "UPDATE memories SET text = ?2, kind = ?3, paths = ?4, pinned = ?5, status = ?6, \
             stale = CASE WHEN ?7 THEN 0 ELSE stale END, \
             commit_id = CASE WHEN ?7 AND ?8 IS NOT NULL THEN ?8 ELSE commit_id END, \
             updated = ?9 WHERE id = ?1",
            params![
                id,
                text,
                e.kind.unwrap_or(old.kind).label(),
                e.paths.as_ref().unwrap_or(&old.paths).join("\n"),
                e.pinned.unwrap_or(old.pinned),
                e.status.unwrap_or(old.status).label(),
                checked,
                head,
                now_unix()
            ],
        )?;
        drop(db);
        self.get(id)?.ok_or_else(|| anyhow!("lost #{id}"))
    }

    pub fn forget(&self, id: i64) -> Result<Memory> {
        let m = self.get(id)?.ok_or_else(|| anyhow!("no memory #{id}"))?;
        self.db()
            .execute("DELETE FROM memories WHERE id = ?1", [id])?;
        Ok(m)
    }

    /// Every memory in these projects with one of these statuses: pinned
    /// first, then the newest.
    pub fn list(&self, scopes: &[String], statuses: &[MemoryStatus]) -> Result<Vec<Memory>> {
        let sql = format!(
            "SELECT {COLS} FROM memories WHERE project IN ({}) AND status IN ({}) \
             ORDER BY pinned DESC, updated DESC",
            marks(1, scopes.len()),
            marks(1 + scopes.len(), statuses.len()),
        );
        let args = scopes
            .iter()
            .cloned()
            .chain(statuses.iter().map(|s| s.label().to_string()));
        let db = self.db();
        let mut st = db.prepare_cached(&sql)?;
        let v = st
            .query_map(params_from_iter(args), row_memory)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    pub fn pinned(&self, scopes: &[String]) -> Result<Vec<Memory>> {
        Ok(self
            .list(scopes, &[MemoryStatus::Active])?
            .into_iter()
            .filter(|m| m.pinned && m.kind != MemoryKind::Handoff)
            .collect())
    }

    pub fn handoff(&self, project: &str, branch: &str) -> Result<Option<Memory>> {
        Ok(self
            .db()
            .query_row(
                &format!(
                    "SELECT {COLS} FROM memories WHERE project = ?1 AND kind = 'handoff' \
                     AND branch = ?2 AND status = 'active'"
                ),
                params![project, branch],
                row_memory,
            )
            .optional()?)
    }

    /// The best matches for `query` among these projects' memories.
    pub fn search(
        &self,
        scopes: &[String],
        query: &str,
        limit: usize,
        statuses: &[MemoryStatus],
    ) -> Result<Vec<Hit>> {
        let words = terms(query);
        if words.is_empty() || scopes.is_empty() || statuses.is_empty() {
            return Ok(vec![]);
        }
        // Quoted, so nothing typed reads as FTS syntax; longer words match
        // as prefixes too ("config" finds "configuration").
        let fts = words
            .iter()
            .map(|w| {
                if w.chars().count() >= 4 {
                    format!("\"{w}\"*")
                } else {
                    format!("\"{w}\"")
                }
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let cols = COLS
            .split(", ")
            .map(|c| format!("m.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {cols}, bm25(memories_fts, 1.0, 0.5) FROM memories_fts \
             JOIN memories m ON m.id = memories_fts.rowid \
             WHERE memories_fts MATCH ?1 AND m.project IN ({}) AND m.status IN ({}) \
             ORDER BY 15 LIMIT 60",
            marks(2, scopes.len()),
            marks(2 + scopes.len(), statuses.len()),
        );
        let args = std::iter::once(fts)
            .chain(scopes.iter().cloned())
            .chain(statuses.iter().map(|s| s.label().to_string()));
        let rows: Vec<(Memory, f64)> = {
            let db = self.db();
            let mut st = db.prepare_cached(&sql)?;
            let v = st
                .query_map(params_from_iter(args), |r| Ok((row_memory(r)?, r.get(14)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            v
        };
        let wanted: Vec<String> = words.iter().map(|w| stem(w)).collect();
        let mut hits: Vec<Hit> = rows
            .into_iter()
            .map(|(m, rank)| {
                let have: HashSet<String> = terms(&format!("{} {}", m.text, m.paths.join(" ")))
                    .into_iter()
                    .map(|t| stem(&t))
                    .collect();
                let matched = wanted
                    .iter()
                    .filter(|w| {
                        have.contains(*w)
                            || (w.chars().count() >= 4 && have.iter().any(|h| h.starts_with(*w)))
                    })
                    .count();
                let coverage = matched as f64 / wanted.len() as f64;
                // The project's own beat the ones around it, which beat the
                // ones every project shares.
                let near = match scopes.iter().position(|s| *s == m.project) {
                    Some(0) => 1.0,
                    Some(i) if i + 1 < scopes.len() => 0.9,
                    _ => 0.8,
                };
                let mut score = -rank * (0.4 + coverage) * near;
                if m.stale {
                    score *= 0.7;
                }
                score += 0.05 * (m.uses as f64).ln_1p();
                Hit {
                    memory: m,
                    score,
                    matched,
                }
            })
            .filter(|h| h.matched > 0)
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        hits.truncate(limit);
        Ok(hits)
    }

    /// Handed to an agent: counts towards what's kept when it's tidied.
    pub fn touch(&self, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let sql = format!(
            "UPDATE memories SET uses = uses + 1, last_used = ?1 WHERE id IN ({})",
            marks(2, ids.len())
        );
        let now = now_unix();
        let args: Vec<rusqlite::types::Value> = std::iter::once(now.into())
            .chain(ids.iter().map(|i| (*i).into()))
            .collect();
        self.db().execute(&sql, params_from_iter(args))?;
        Ok(())
    }

    /// Suggestions nobody looked at in a month go.
    pub fn expire(&self) -> Result<usize> {
        Ok(self.db().execute(
            "DELETE FROM memories WHERE status = 'candidate' AND created < ?1",
            [now_unix() - 30 * 86400],
        )?)
    }

    /// How far a session's transcript has been read.
    pub fn read_to(&self, session: &str, transcript: &str) -> Result<u64> {
        let got: Option<(String, i64)> = self
            .db()
            .query_row(
                "SELECT transcript, read_to FROM sessions WHERE id = ?1",
                [session],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(match got {
            Some((t, n)) if t == transcript => n.max(0) as u64,
            _ => 0,
        })
    }

    pub fn set_read_to(&self, session: &str, transcript: &str, to: u64) -> Result<()> {
        let db = self.db();
        db.execute(
            "INSERT INTO sessions (id, transcript, read_to, updated) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(id) DO UPDATE SET transcript = ?2, read_to = ?3, updated = ?4",
            params![session, transcript, to as i64, now_unix()],
        )?;
        db.execute(
            "DELETE FROM sessions WHERE updated < ?1",
            [now_unix() - 90 * 86400],
        )?;
        Ok(())
    }

    /// Mark the project's memories whose files changed since they were
    /// written, and clear the ones whose files are back as they were. Runs
    /// git once per memory with paths, so at most every few minutes per
    /// project, and off the async threads.
    pub fn check_stale(&self, project: &Path) {
        let key = project.display().to_string();
        {
            let mut checked = self.checked.lock().unwrap_or_else(|e| e.into_inner());
            if checked
                .get(&key)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(300))
            {
                return;
            }
            checked.insert(key.clone(), Instant::now());
        }
        if !project.join(".git").exists() {
            return;
        }
        let rows: Vec<(i64, String, String, bool)> = {
            let db = self.db();
            let Ok(mut st) = db.prepare_cached(
                "SELECT id, paths, commit_id, stale FROM memories WHERE project = ?1 \
                 AND status = 'active' AND paths != '' AND commit_id IS NOT NULL LIMIT 300",
            ) else {
                return;
            };
            let Ok(v) = st
                .query_map([&key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .and_then(|r| r.collect::<rusqlite::Result<Vec<_>>>())
            else {
                return;
            };
            v
        };
        for (id, paths, commit, was) in rows {
            let paths: Vec<&str> = paths
                .lines()
                .filter(|p| !p.is_empty() && !Path::new(p).is_absolute())
                .collect();
            if paths.is_empty() {
                continue;
            }
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(project)
                .args(["diff", "--quiet", &commit, "HEAD", "--"])
                .args(&paths)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            // 1: they differ. Anything else but 0 is a commit git no longer
            // has (history rewritten); say nothing about those.
            let now = match out.ok().and_then(|s| s.code()) {
                Some(0) => false,
                Some(1) => true,
                _ => continue,
            };
            if now != was {
                let _ = self.db().execute(
                    "UPDATE memories SET stale = ?2 WHERE id = ?1",
                    params![id, now],
                );
            }
        }
    }
}

fn row_memory(r: &Row) -> rusqlite::Result<Memory> {
    let kind: String = r.get(2)?;
    let paths: String = r.get(4)?;
    let status: String = r.get(7)?;
    Ok(Memory {
        id: r.get(0)?,
        project: r.get(1)?,
        kind: MemoryKind::parse(&kind).unwrap_or(MemoryKind::Note),
        text: r.get(3)?,
        paths: paths
            .lines()
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect(),
        branch: r.get(5)?,
        pinned: r.get(6)?,
        status: MemoryStatus::parse(&status).unwrap_or(MemoryStatus::Archived),
        source: r.get(8)?,
        stale: r.get(9)?,
        created: r.get(10)?,
        updated: r.get(11)?,
        last_used: r.get(12)?,
        uses: r.get::<_, i64>(13)?.max(0) as u32,
    })
}

/// `?from, ?from+1, …` for an IN list.
fn marks(from: usize, n: usize) -> String {
    (from..from + n)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The project a folder belongs to: its repo's main checkout (a worktree
/// counts as the repo it came from, so an agent's worktree shares the
/// project's memory), or the folder itself outside git. A repo cloned inside
/// another is a project of its own; a submodule too.
pub fn project_of(dir: &Path) -> PathBuf {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    for d in dir.ancestors() {
        let git = d.join(".git");
        if git.is_dir() {
            return d.to_path_buf();
        }
        if git.is_file() {
            return std::fs::read_to_string(&git)
                .ok()
                .and_then(|s| main_checkout(d, &s))
                .unwrap_or_else(|| d.to_path_buf());
        }
    }
    dir
}

/// For a worktree's `.git` file (`gitdir: <repo>/.git/worktrees/<name>`),
/// the repo it belongs to.
fn main_checkout(dir: &Path, dotgit: &str) -> Option<PathBuf> {
    let g = Path::new(dotgit.trim().strip_prefix("gitdir:")?.trim());
    let g = if g.is_absolute() {
        g.to_path_buf()
    } else {
        dir.join(g)
    };
    let worktrees = g.parent()?;
    if worktrees.file_name()? != "worktrees" {
        return None;
    }
    let gitdir = worktrees.parent()?;
    // A bare repo's worktrees hang off the repo folder itself.
    let repo = if gitdir.file_name()? == ".git" {
        gitdir.parent()?
    } else {
        gitdir
    };
    Some(repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf()))
}

/// Whose memories apply in a project: its own, those of the folders around
/// it (a repo cloned inside a project gets that project's too), and those
/// every project shares (""). Nearest first.
pub fn scopes(project: &Path) -> Vec<String> {
    let mut v: Vec<String> = project
        .ancestors()
        .map(|p| p.display().to_string())
        .collect();
    v.push(String::new());
    v
}

/// The commit `dir` is on, for telling later whether files changed.
pub fn head(dir: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Paths as given (relative to `dir`, or absolute) made relative to the
/// project where they're inside it.
pub fn project_paths(dir: &Path, project: &Path, paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for p in paths.iter().map(|p| p.trim()).filter(|p| !p.is_empty()) {
        let abs = if Path::new(p).is_absolute() {
            PathBuf::from(p)
        } else {
            dir.join(p)
        };
        let abs = abs.canonicalize().unwrap_or(abs);
        let rel = match abs.strip_prefix(project) {
            Ok(r) if !r.as_os_str().is_empty() => r.display().to_string(),
            Ok(_) => continue,
            // A worktree's files are the project's files.
            Err(_) => match worktree_rel(&abs) {
                Some(r) => r,
                None => abs.display().to_string(),
            },
        };
        if !out.contains(&rel) {
            out.push(rel);
        }
    }
    out
}

/// A path inside one of pitwall's worktrees, relative to that worktree.
fn worktree_rel(abs: &Path) -> Option<String> {
    let under = pitwall_core::paths::worktrees();
    let under = under.canonicalize().unwrap_or(under);
    let rest = abs.strip_prefix(&under).ok()?;
    let mut parts = rest.components();
    parts.next()?;
    let rel = parts.as_path();
    (!rel.as_os_str().is_empty()).then(|| rel.display().to_string())
}

/// Words worth searching on: lowercased, without the filler every prompt
/// has. Identifiers split at `_` and `.` the way the index splits them.
pub fn terms(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| {
            let n = w.chars().count();
            (2..=40).contains(&n)
                && !(w.chars().all(|c| c.is_ascii_digit()) && n < 3)
                && !STOP.contains(&w.as_str())
        })
        .filter(|w| seen.insert(w.clone()))
        .take(32)
        .collect()
}

/// Near enough to the index's stemmer for counting which words matched.
fn stem(w: &str) -> String {
    let n = w.chars().count();
    for suf in ["ing", "ed", "es", "s"] {
        if n > suf.len() + 3 && w.ends_with(suf) {
            return w[..w.len() - suf.len()].to_string();
        }
    }
    w.to_string()
}

const STOP: &[&str] = &[
    "a", "about", "above", "after", "again", "all", "also", "am", "an", "and", "any", "are", "as",
    "at", "be", "because", "been", "before", "being", "below", "between", "both", "but", "by",
    "can", "could", "did", "do", "does", "doing", "done", "down", "during", "each", "else", "few",
    "for", "from", "further", "get", "got", "had", "has", "have", "having", "he", "her", "here",
    "hers", "him", "his", "how", "i", "if", "in", "into", "is", "it", "its", "itself", "just",
    "let", "lets", "like", "make", "me", "might", "more", "most", "much", "must", "my", "need",
    "no", "nor", "not", "now", "of", "off", "ok", "okay", "on", "once", "one", "only", "or",
    "other", "our", "ours", "out", "over", "own", "please", "same", "see", "she", "should", "so",
    "some", "such", "sure", "than", "thank", "thanks", "that", "the", "their", "them", "then",
    "there", "these", "they", "thing", "things", "this", "those", "through", "to", "too", "try",
    "under", "until", "up", "us", "use", "very", "want", "was", "way", "we", "well", "were",
    "what", "when", "where", "which", "while", "who", "why", "will", "with", "would", "yes", "you",
    "your", "yours",
];

/// The memory parts of the daemon: the store, and what each session has
/// been handed already.
pub struct Keeper {
    pub store: Store,
    /// Memories each session was handed, so a prompt doesn't repeat them.
    seen: Mutex<HashMap<String, (Instant, HashSet<i64>)>>,
    pub learner: learn::Learner,
}

impl Keeper {
    pub fn new(store: Store) -> Keeper {
        Keeper {
            store,
            seen: Mutex::new(HashMap::new()),
            learner: learn::Learner::default(),
        }
    }

    /// Run `f` on the session's handed-over set.
    pub fn with_seen<T>(&self, session: &str, f: impl FnOnce(&mut HashSet<i64>) -> T) -> T {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.retain(|_, (t, _)| t.elapsed() < Duration::from_secs(2 * 86400));
        let e = seen
            .entry(session.to_string())
            .or_insert_with(|| (Instant::now(), HashSet::new()));
        e.0 = Instant::now();
        f(&mut e.1)
    }

    /// After a compaction the agent no longer has what it was handed.
    pub fn forget_seen(&self, session: &str) {
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(project: &str, kind: MemoryKind, text: &str) -> New {
        New {
            project: project.into(),
            kind,
            text: text.into(),
            paths: vec![],
            branch: None,
            pinned: false,
            status: MemoryStatus::Active,
            source: "you".into(),
            commit: None,
        }
    }

    #[test]
    fn finds_by_words_and_ranks_the_project_first() {
        let s = Store::in_memory();
        s.add(new(
            "/p",
            MemoryKind::Gotcha,
            "The daemon socket path must stay under 104 bytes on macOS",
        ))
        .unwrap();
        s.add(new(
            "/p",
            MemoryKind::Convention,
            "Comments explain the constraint, not the code",
        ))
        .unwrap();
        s.add(new(
            "",
            MemoryKind::Fact,
            "The socket for every project lives in ~/.pitwall",
        ))
        .unwrap();
        s.add(new("/other", MemoryKind::Fact, "socket path daemon macOS"))
            .unwrap();
        let hits = s
            .search(
                &scopes(Path::new("/p")),
                "why does the daemon socket fail on macos?",
                10,
                &[MemoryStatus::Active],
            )
            .unwrap();
        let texts: Vec<&str> = hits.iter().map(|h| h.memory.text.as_str()).collect();
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[0].starts_with("The daemon socket"));
        assert_eq!(hits[0].matched, 3);
        // Prefixes and plurals.
        let hits = s
            .search(
                &scopes(Path::new("/p")),
                "comment",
                10,
                &[MemoryStatus::Active],
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn typed_punctuation_is_not_query_syntax() {
        let s = Store::in_memory();
        s.add(new("/p", MemoryKind::Fact, "Use NEAR() carefully"))
            .unwrap();
        for q in ["\"unbalanced", "a AND OR NOT (", "col:umn * ^", "NEAR(x y)"] {
            s.search(&scopes(Path::new("/p")), q, 5, &[MemoryStatus::Active])
                .unwrap();
        }
    }

    #[test]
    fn saying_it_again_keeps_one() {
        let s = Store::in_memory();
        let mut c = new(
            "/p",
            MemoryKind::Fact,
            "Release builds need cargo zigbuild for musl",
        );
        c.status = MemoryStatus::Candidate;
        let (a, again) = s.add(c).unwrap();
        assert!(!again);
        let (b, again) = s
            .add(new(
                "/p",
                MemoryKind::Fact,
                "release builds need cargo-zigbuild for musl.",
            ))
            .unwrap();
        assert!(again);
        assert_eq!(a.id, b.id);
        // An agent saying it too makes it more than a suggestion.
        assert_eq!(b.status, MemoryStatus::Active);
        let (c, again) = s
            .add(new(
                "/p",
                MemoryKind::Fact,
                "Release builds are slow on CI runners",
            ))
            .unwrap();
        assert!(!again && c.id != a.id);
    }

    #[test]
    fn a_branch_has_one_handoff() {
        let s = Store::in_memory();
        let mut h = new("/p", MemoryKind::Handoff, "Halfway through the parser");
        h.branch = Some("fix-x".into());
        let (a, _) = s.add(h).unwrap();
        let mut h = new("/p", MemoryKind::Handoff, "Parser done, tests left");
        h.branch = Some("fix-x".into());
        let (b, _) = s.add(h).unwrap();
        assert_eq!(a.id, b.id);
        assert_eq!(
            s.handoff("/p", "fix-x").unwrap().unwrap().text,
            "Parser done, tests left"
        );
        assert!(s.handoff("/p", "main").unwrap().is_none());
    }

    #[test]
    fn edits_reindex_and_forgetting_unindexes() {
        let s = Store::in_memory();
        let (m, _) = s.add(new("/p", MemoryKind::Fact, "Uses postgres")).unwrap();
        let e = MemoryEdit {
            text: Some("Uses sqlite now".into()),
            pinned: Some(true),
            ..Default::default()
        };
        let m = s.edit(m.id, &e, None).unwrap();
        assert!(m.pinned);
        let sc = scopes(Path::new("/p"));
        assert!(s
            .search(&sc, "postgres", 5, &[MemoryStatus::Active])
            .unwrap()
            .is_empty());
        assert_eq!(
            s.search(&sc, "sqlite", 5, &[MemoryStatus::Active])
                .unwrap()
                .len(),
            1
        );
        assert_eq!(s.pinned(&sc).unwrap().len(), 1);
        s.forget(m.id).unwrap();
        assert!(s
            .search(&sc, "sqlite", 5, &[MemoryStatus::Active])
            .unwrap()
            .is_empty());
        assert!(s.get(m.id).unwrap().is_none());
    }

    #[test]
    fn transcripts_are_read_on_from_where_they_were_left() {
        let s = Store::in_memory();
        assert_eq!(s.read_to("s1", "/t.jsonl").unwrap(), 0);
        s.set_read_to("s1", "/t.jsonl", 420).unwrap();
        assert_eq!(s.read_to("s1", "/t.jsonl").unwrap(), 420);
        // Another file under the same id starts over.
        assert_eq!(s.read_to("s1", "/u.jsonl").unwrap(), 0);
    }

    #[test]
    fn worktrees_share_their_repos_project() {
        let tmp = std::env::temp_dir().join(format!("pitwall-mem-proj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("repo/.git/worktrees/wt")).unwrap();
        std::fs::create_dir_all(tmp.join("repo/src")).unwrap();
        std::fs::create_dir_all(tmp.join("wt/src")).unwrap();
        std::fs::write(
            tmp.join("wt/.git"),
            format!("gitdir: {}\n", tmp.join("repo/.git/worktrees/wt").display()),
        )
        .unwrap();
        std::fs::create_dir_all(tmp.join("repo/vendor/lib/.git")).unwrap();
        let repo = tmp.join("repo").canonicalize().unwrap();
        assert_eq!(project_of(&tmp.join("repo/src")), repo);
        assert_eq!(project_of(&tmp.join("wt/src")), repo);
        assert_eq!(
            project_of(&tmp.join("repo/vendor/lib")),
            repo.join("vendor/lib")
        );
        let sc = scopes(&repo.join("vendor/lib"));
        assert_eq!(sc[0], repo.join("vendor/lib").display().to_string());
        assert!(sc.contains(&repo.display().to_string()));
        assert_eq!(sc.last().unwrap(), "");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn stale_when_its_files_change() {
        let tmp = std::env::temp_dir().join(format!("pitwall-mem-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git")
                .arg("-C")
                .arg(&tmp)
                .args(args)
                .output()
                .unwrap()
                .status
                .success());
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(tmp.join("a.rs"), "a\n").unwrap();
        std::fs::write(tmp.join("b.rs"), "b\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "one"]);
        let project = project_of(&tmp);
        let s = Store::in_memory();
        let mut n = new(
            &project.display().to_string(),
            MemoryKind::Fact,
            "a.rs holds the parser",
        );
        n.paths = vec!["a.rs".into()];
        n.commit = head(&project);
        let (m, _) = s.add(n).unwrap();
        std::fs::write(tmp.join("b.rs"), "b2\n").unwrap();
        git(&["commit", "-qam", "two"]);
        s.check_stale(&project);
        assert!(!s.get(m.id).unwrap().unwrap().stale, "b.rs isn't its file");
        std::fs::write(tmp.join("a.rs"), "a2\n").unwrap();
        git(&["commit", "-qam", "three"]);
        s.checked.lock().unwrap().clear();
        s.check_stale(&project);
        assert!(s.get(m.id).unwrap().unwrap().stale);
        // Confirmed against the project as it is now.
        let m = s
            .edit(
                m.id,
                &MemoryEdit {
                    confirm: true,
                    ..Default::default()
                },
                head(&project),
            )
            .unwrap();
        assert!(!m.stale);
        s.checked.lock().unwrap().clear();
        s.check_stale(&project);
        assert!(!s.get(m.id).unwrap().unwrap().stale);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
