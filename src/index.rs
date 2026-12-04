use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use notify::{Event, EventKind, RecursiveMode, Watcher, event::ModifyKind};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    discovery::{self, MAX_SOURCE_BYTES},
    exclusions::{Policy, Scope},
};

const SCHEMA_VERSION: i64 = 1;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ModuleMatch {
    pub kind: &'static str,
    pub key: String,
    pub path: String,
    pub line: Option<usize>,
    pub module: String,
    pub area: Option<String>,
    pub name: String,
    pub editable: bool,
    pub etc: String,
    pub view: Option<String>,
    pub preferred: bool,
}

#[derive(Default)]
struct WatchScope {
    exclusions: Scope,
    manifest: Option<PathBuf>,
}

impl WatchScope {
    fn ignores(&self, magento: &Path, database_files: &[PathBuf], event: &Event) -> bool {
        matches!(event.kind, EventKind::Access(_))
            || (!event.paths.is_empty()
                && event.paths.iter().all(|path| {
                    database_files.contains(path)
                        || (!matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)))
                            && !self
                                .manifest
                                .as_ref()
                                .is_some_and(|manifest| manifest.starts_with(path))
                            && self.exclusions.ignores_event(magento, path))
                }))
    }
}

pub struct Index {
    project: PathBuf,
    magento: PathBuf,
    connection: Connection,
    dirty: Arc<AtomicBool>,
    watcher: Option<notify::RecommendedWatcher>,
    watch_lost: Arc<AtomicBool>,
    watch_scope: Arc<RwLock<Arc<WatchScope>>>,
    next_poll: Instant,
    policy: Policy,
    committed_policy: Option<Policy>,
    _writer: File,
}

impl Index {
    pub fn open(project: &Path, magento: &Path, database: &Path) -> Result<Self> {
        let directory = database
            .parent()
            .context("Index database requires a parent directory")?;
        fs::create_dir_all(directory)?;
        let writer = acquire_lock(&database.with_extension("writer.lock"))?;
        Self::open_with_writer(project, magento, database, writer)
    }

    pub(crate) fn open_with_writer(
        project: &Path,
        magento: &Path,
        database: &Path,
        writer: File,
    ) -> Result<Self> {
        let project = project
            .canonicalize()
            .context("Canonicalize project directory")?;
        let magento = discovery::resolve_root(&project, magento)?;
        let directory = database
            .parent()
            .context("Index database requires a parent directory")?;
        fs::create_dir_all(directory)?;
        let directory = directory.canonicalize()?;
        let database = directory.join(
            database
                .file_name()
                .context("Index database needs a file name")?,
        );
        let database_files = ["", "-wal", "-shm", "-journal"].map(|suffix| {
            let mut path = database.as_os_str().to_os_string();
            path.push(suffix);
            PathBuf::from(path)
        });
        let dirty = Arc::new(AtomicBool::new(true));
        let changed = Arc::clone(&dirty);
        let watch_lost = Arc::new(AtomicBool::new(false));
        let lost = Arc::clone(&watch_lost);
        let watch_scope = Arc::new(RwLock::new(Arc::new(WatchScope::default())));
        let scope = Arc::clone(&watch_scope);
        let watched_root = magento.clone();
        let handler = move |event: notify::Result<Event>| {
            match event {
                Ok(event) if !event.need_rescan() => {
                    if scope
                        .read()
                        .is_ok_and(|scope| scope.ignores(&watched_root, &database_files, &event))
                    {
                        return;
                    }
                }
                Ok(_) | Err(_) => lost.store(true, Ordering::Release),
            }
            changed.store(true, Ordering::Release);
        };
        let watcher = notify::RecommendedWatcher::new(
            handler,
            notify::Config::default().with_follow_symlinks(false),
        )
        .and_then(|mut watcher| {
            watcher.watch(&project, RecursiveMode::Recursive)?;
            Ok(watcher)
        })
        .ok();

        let connection = Connection::open(database)?;
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version == 0 {
            connection.execute_batch(
                "BEGIN IMMEDIATE;
                 CREATE TABLE scope (project TEXT NOT NULL, magento TEXT NOT NULL);
                 CREATE TABLE source (
                     path TEXT PRIMARY KEY, root TEXT NOT NULL, etc TEXT NOT NULL, view TEXT,
                     editable INTEGER NOT NULL, fingerprint BLOB, status TEXT NOT NULL
                 );
                 CREATE TABLE module (
                     source TEXT NOT NULL REFERENCES source(path) ON DELETE CASCADE,
                     name TEXT NOT NULL, lookup_key TEXT NOT NULL, start_byte INTEGER NOT NULL,
                     end_byte INTEGER NOT NULL, PRIMARY KEY (source, name)
                 );
                 CREATE INDEX module_lookup ON module(lookup_key, name, source);
                 PRAGMA user_version=1;
                 COMMIT;",
            )?;
        }
        ensure!(
            version == 0 || version == SCHEMA_VERSION,
            "Incompatible Magento index schema."
        );
        let scope = (
            project.to_str().context("Project path is not UTF-8")?,
            magento.to_str().context("Magento root is not UTF-8")?,
        );
        let stored = connection
            .query_row("SELECT project, magento FROM scope", [], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .optional()?;
        if let Some((project, magento)) = stored {
            ensure!(
                (project.as_str(), magento.as_str()) == scope,
                "Index belongs to another Magento root."
            );
        } else {
            connection.execute(
                "INSERT INTO scope VALUES (?1, ?2)",
                params![scope.0, scope.1],
            )?;
        }
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS index_state (
            id INTEGER PRIMARY KEY CHECK(id = 1), exclusion_policy TEXT NOT NULL
        );",
        )?;
        Ok(Self {
            project,
            magento,
            connection,
            dirty,
            watcher,
            watch_lost,
            watch_scope,
            next_poll: Instant::now(),
            policy: Policy::default(),
            committed_policy: None,
            _writer: writer,
        })
    }

    pub(crate) fn set_exclusion_policy(&mut self, policy: Policy) {
        if self.policy != policy {
            self.policy = policy;
            self.dirty.store(true, Ordering::Release);
        }
    }

    pub(crate) fn exclusion_refresh_pending(&self, policy: &Policy) -> bool {
        self.committed_policy.as_ref() != Some(policy)
            || self.dirty.load(Ordering::Acquire)
            || ((self.watcher.is_none() || self.watch_lost.load(Ordering::Acquire))
                && Instant::now() >= self.next_poll)
    }

    pub(crate) fn has_committed_policy(database: &Path, policy: &Policy) -> Result<bool> {
        if !database.is_file() {
            return Ok(false);
        }
        let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let stored = connection
            .query_row(
                "SELECT exclusion_policy FROM index_state WHERE id = 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(stored == Some(serde_json::to_string(policy)?))
    }

    /// Reconcile within the given time. This also handles a lost watcher event or a restart.
    pub fn refresh(&mut self, timeout: Duration) -> Result<bool> {
        self.dirty.store(true, Ordering::Release);
        self.ensure_fresh(timeout)
    }

    pub(crate) fn ensure_fresh(&mut self, timeout: Duration) -> Result<bool> {
        let started = Instant::now();
        if (self.watcher.is_none() || self.watch_lost.load(Ordering::Acquire))
            && started >= self.next_poll
        {
            self.dirty.store(true, Ordering::Release);
        }
        while self.dirty.swap(false, Ordering::AcqRel) {
            match self.reconcile(started, timeout) {
                Ok(true) => self.next_poll = Instant::now() + Duration::from_millis(250),
                result => {
                    self.dirty.store(true, Ordering::Release);
                    return result;
                }
            }
        }
        Ok(true)
    }

    fn reconcile(&mut self, started: Instant, timeout: Duration) -> Result<bool> {
        if started.elapsed() >= timeout {
            return Ok(false);
        }
        let scope = Arc::new(WatchScope {
            exclusions: self.policy.scope(&self.project, &self.magento, &[]),
            manifest: discovery::composer_manifest(&self.project, &self.magento)?,
        });
        // Use the same resolved policy for the watcher and this inventory.
        *self.watch_scope.write().expect("watch scope lock") = Arc::clone(&scope);
        let inventory = discovery::modules(
            &self.project,
            &self.magento,
            &scope.exclusions,
            scope.manifest.as_deref(),
        )?;
        let tx = self.connection.transaction()?;
        let old_paths = {
            let mut statement = tx.prepare("SELECT path FROM source")?;
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for path in old_paths {
            if !inventory.contains_key(&path) {
                tx.execute("DELETE FROM source WHERE path = ?1", [path])?;
            }
        }
        for (path, source) in inventory {
            if started.elapsed() >= timeout {
                return Ok(false);
            }
            let bytes = discovery::read_limited(&source.file, MAX_SOURCE_BYTES);
            let fingerprint = bytes
                .as_ref()
                .ok()
                .map(|bytes| Sha256::digest(bytes).to_vec());
            let old = tx
                .query_row(
                    "SELECT fingerprint FROM source WHERE path = ?1",
                    [&path],
                    |row| row.get::<_, Option<Vec<u8>>>(0),
                )
                .optional()?;
            if old.as_ref() == Some(&fingerprint) && fingerprint.is_some() {
                tx.execute("UPDATE source SET root=?2, etc=?3, view=?4, editable=?5
                            WHERE path=?1 AND (root IS NOT ?2 OR etc IS NOT ?3 OR view IS NOT ?4 OR editable IS NOT ?5)",
                    params![path, source.root, source.etc, source.view, source.editable])?;
                continue;
            }

            let (status, declarations) = match &bytes {
                Ok(bytes) => match discovery::declarations(bytes) {
                    Ok(declarations) => ("ok", declarations),
                    Err(_) => ("malformed", Vec::new()),
                },
                Err(_) => ("unreadable", Vec::new()),
            };
            tx.execute("DELETE FROM source WHERE path = ?1", [&path])?;
            tx.execute(
                "INSERT INTO source VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    path,
                    source.root,
                    source.etc,
                    source.view,
                    source.editable,
                    fingerprint,
                    status
                ],
            )?;
            for (name, span) in declarations {
                tx.execute(
                    "INSERT INTO module VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![path, name, name.to_lowercase(), span.start, span.end],
                )?;
            }
        }
        if started.elapsed() >= timeout {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO index_state (id, exclusion_policy) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET exclusion_policy = excluded.exclusion_policy
             WHERE index_state.exclusion_policy != excluded.exclusion_policy",
            [serde_json::to_string(&self.policy)?],
        )?;
        tx.commit()?;
        self.committed_policy = Some(self.policy.clone());
        Ok(true)
    }

    /// Read matching declarations from the current committed snapshot.
    pub fn query(&self, name: &str, path: Option<&str>) -> Result<Vec<ModuleMatch>> {
        let mut statement = self.connection.prepare_cached(
            "WITH candidates AS (
                 SELECT m.name, m.lookup_key, s.root, s.editable, s.etc, s.view,
                        row_number() OVER (PARTITION BY m.name ORDER BY s.editable DESC, s.root) = 1 AS preferred
                 FROM module m JOIN source s ON s.path = m.source
                 WHERE instr(m.lookup_key, ?1) > 0
             )
             SELECT name, root, editable, etc, view, preferred FROM candidates
             WHERE ?2 IS NULL OR root = ?2 OR instr(root, ?2 || '/') = 1
             ORDER BY CASE WHEN lookup_key = ?1 THEN 0 WHEN instr(lookup_key, ?1) = 1 THEN 1 ELSE 2 END,
                      lookup_key, name, preferred DESC, root"
        )?;
        let records = statement
            .query_map(params![name.trim().to_lowercase(), path], |row| {
                let name: String = row.get(0)?;
                Ok(ModuleMatch {
                    kind: "module",
                    key: name.clone(),
                    module: name.clone(),
                    name,
                    path: row.get(1)?,
                    editable: row.get(2)?,
                    etc: row.get(3)?,
                    view: row.get(4)?,
                    preferred: row.get(5)?,
                    line: None,
                    area: None,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(records)
    }

    pub(crate) fn incomplete_sources(&self, path: Option<&str>) -> Result<Vec<String>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT path FROM source WHERE status != 'ok'
             AND (?1 IS NULL OR root = ?1 OR instr(root, ?1 || '/') = 1)
             ORDER BY path",
        )?;
        Ok(statement
            .query_map([path], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.magento
    }
}

pub(crate) fn acquire_lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    file.try_lock()
        .with_context(|| format!("Magento state is busy: {}", path.display()))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use notify::event::{DataChange, RenameMode};

    use super::*;

    #[test]
    fn watcher_ignores_excluded_output_but_observes_layout_and_scope_changes() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let log_dir = root.join("var/log");
        fs::create_dir_all(&log_dir).unwrap();
        let manifest = log_dir.join("composer-layout.json");
        let log = log_dir.join("system.log");
        let source = root.join("app/code/Acme/Module/etc/module.xml");
        let watcher = WatchScope {
            exclusions: Policy::default().scope(&root, &root, &[]),
            manifest: Some(manifest.clone()),
        };
        let update = |path| {
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content))).add_path(path)
        };
        assert!(watcher.ignores(&root, &[], &update(log.clone())));
        for path in [manifest, log_dir, source.clone()] {
            assert!(!watcher.ignores(&root, &[], &update(path)));
        }
        let rename = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(log)
            .add_path(source);
        assert!(!watcher.ignores(&root, &[], &rename));
    }
}
