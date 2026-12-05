use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Result;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use crate::{
    discovery::{MAX_SOURCE_BYTES, module_order_file, read_limited, relative, source_target},
    exclusions::Scope,
    observers::{self, Declaration, IncompleteSource, Record, Snapshot},
};

pub(super) fn create_tables(db: &Connection) -> Result<()> {
    db.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS observer_source (
             path TEXT PRIMARY KEY,
             etc TEXT NOT NULL,
             area TEXT,
             fingerprint BLOB,
             readable INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS observer (
             id INTEGER PRIMARY KEY,
             source TEXT NOT NULL REFERENCES observer_source(path) ON DELETE CASCADE,
             event TEXT NOT NULL,
             lookup_key TEXT NOT NULL,
             name TEXT NOT NULL,
             line INTEGER NOT NULL,
             instance TEXT,
             disabled INTEGER
         );
         CREATE INDEX IF NOT EXISTS observer_by_source ON observer(source);
         CREATE TABLE IF NOT EXISTS observer_order (
             id INTEGER PRIMARY KEY CHECK(id = 1),
             modules TEXT
         );
         COMMIT;",
    )?;
    Ok(())
}

pub(super) fn reconcile(
    db: &Connection,
    project: &Path,
    magento: &Path,
    scope: &Scope,
    roots: &BTreeMap<PathBuf, bool>,
    started: Instant,
    timeout: Duration,
) -> Result<bool> {
    let old_sources = {
        let mut stmt = db.prepare("SELECT path, fingerprint FROM observer_source")?;
        stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?
    };
    let mut scan = Scan {
        db,
        project,
        magento,
        scope,
        old_sources,
        started,
        timeout,
    };
    for root in roots.keys() {
        if scan.expired() {
            return Ok(false);
        }
        let etc = root.join("etc");
        if !scan.directory(&etc)? {
            return Ok(false);
        }
    }
    for path in scan.old_sources.into_keys() {
        db.execute("DELETE FROM observer_source WHERE path = ?1", [path])?;
    }
    let modules = module_order_file(project, magento)
        .ok()
        .flatten()
        .and_then(|path| read_limited(&path, observers::MAX_CONFIG_BYTES).ok())
        .and_then(|bytes| observers::parse_order(&bytes))
        .map(|modules| serde_json::to_string(&modules))
        .transpose()?;
    db.execute(
        "INSERT INTO observer_order (id, modules) VALUES (1, ?1)
         ON CONFLICT(id) DO UPDATE SET modules = excluded.modules
         WHERE observer_order.modules IS NOT excluded.modules",
        [modules],
    )?;
    Ok(started.elapsed() < timeout)
}

struct Scan<'a> {
    db: &'a Connection,
    project: &'a Path,
    magento: &'a Path,
    scope: &'a Scope,
    old_sources: BTreeMap<String, Option<Vec<u8>>>,
    started: Instant,
    timeout: Duration,
}

impl Scan<'_> {
    fn expired(&self) -> bool {
        self.started.elapsed() >= self.timeout
    }

    fn directory(&mut self, etc: &Path) -> Result<bool> {
        let entries = match source_target(self.project, self.magento, etc, self.scope) {
            Ok(Some(target)) if target.is_dir() => fs::read_dir(target),
            Ok(_) => return Ok(true),
            Err(error) => Err(error),
        };
        let entries = match entries {
            Ok(entries) => entries,
            Err(error) => {
                self.update(etc, etc, None, Err(error))?;
                return Ok(true);
            }
        };
        self.file(&etc.join("events.xml"), etc, "global")?;
        for entry in entries {
            if self.expired() {
                return Ok(false);
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.update(etc, etc, None, Err(error))?;
                    break;
                }
            };
            let name = entry.file_name();
            if let Some(area) = name.to_str().filter(|name| observers::is_area_name(name))
                && !matches!(entry.file_type(), Ok(kind) if !kind.is_dir() && !kind.is_symlink())
            {
                self.file(&etc.join(area).join("events.xml"), etc, area)?;
            }
        }
        Ok(true)
    }

    fn file(&mut self, file: &Path, etc: &Path, area: &str) -> Result<()> {
        let bytes = match source_target(self.project, self.magento, file, self.scope) {
            Ok(Some(target)) if target.is_file() => read_limited(&target, MAX_SOURCE_BYTES),
            Ok(_) => return Ok(()),
            Err(error) => Err(error),
        };
        self.update(file, etc, Some(area), bytes)
    }

    fn update(
        &mut self,
        file: &Path,
        etc: &Path,
        area: Option<&str>,
        bytes: io::Result<Vec<u8>>,
    ) -> Result<()> {
        let file = relative(self.project, file)?;
        let fingerprint = bytes
            .as_ref()
            .ok()
            .map(|bytes| Sha256::digest(bytes).to_vec());
        let previous = self.old_sources.remove(&file);
        if fingerprint.is_some() && previous.as_ref() == Some(&fingerprint) {
            return Ok(());
        }
        let etc = relative(self.project, etc)?;
        let declarations = bytes
            .ok()
            .and_then(|bytes| observers::parse_events(&bytes).ok());
        self.db
            .execute("DELETE FROM observer_source WHERE path = ?1", [&file])?;
        self.db.execute(
            "INSERT INTO observer_source VALUES (?1, ?2, ?3, ?4, ?5)",
            params![file, etc, area, fingerprint, declarations.is_some()],
        )?;
        let mut stmt = self.db.prepare_cached(
            "INSERT INTO observer (source, event, lookup_key, name, line, instance, disabled)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for row in declarations.into_iter().flatten() {
            stmt.execute(params![
                file,
                row.event,
                row.event.to_lowercase(),
                row.name,
                row.line,
                row.instance,
                row.disabled
            ])?;
        }
        Ok(())
    }
}

pub(super) fn query(db: &Connection, event: &str, effective: bool) -> Result<Snapshot> {
    let mut stmt = db.prepare_cached(
        "SELECT o.event, o.name, o.line, o.instance, o.disabled, s.path, s.area,
                (SELECT m.name FROM module m WHERE m.source = s.etc || '/module.xml'
                 ORDER BY m.start_byte LIMIT 1)
         FROM observer o JOIN observer_source s ON s.path = o.source
         WHERE instr(o.lookup_key, ?1) > 0
         ORDER BY CASE WHEN o.lookup_key = ?1 THEN 0 WHEN instr(o.lookup_key, ?1) = 1 THEN 1 ELSE 2 END,
                  o.lookup_key, o.event, s.path, o.line, o.name, o.id",
    )?;
    let records = stmt
        .query_map([event.to_lowercase()], |row| {
            Ok(Record {
                declaration: Declaration {
                    event: row.get(0)?,
                    name: row.get(1)?,
                    line: row.get(2)?,
                    instance: row.get(3)?,
                    disabled: row.get(4)?,
                },
                path: row.get(5)?,
                area: row.get(6)?,
                module: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = db.prepare_cached(
        "SELECT s.path, s.area,
                (SELECT m.name FROM module m WHERE m.source = s.etc || '/module.xml'
                 ORDER BY m.start_byte LIMIT 1)
         FROM observer_source s
         WHERE NOT s.readable OR (?1 AND EXISTS (
             SELECT 1 FROM source m WHERE m.path = s.etc || '/module.xml' AND m.status != 'ok'
         ))
         ORDER BY s.path",
    )?;
    let incomplete = stmt
        .query_map([effective], |row| {
            Ok(IncompleteSource {
                path: row.get(0)?,
                area: row.get(1)?,
                module: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let order = if effective {
        let modules: Option<String> = db.query_row(
            "SELECT modules FROM observer_order WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        modules.as_deref().map(serde_json::from_str).transpose()?
    } else {
        None
    };
    Ok(Snapshot {
        records,
        incomplete,
        order,
    })
}
