use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Result;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use crate::{
    di::{self, Record, Source},
    discovery::{
        MAX_SOURCE_BYTES, PRIMARY_DI_PATH, config_areas, read_limited, relative, source_target,
    },
    exclusions::Scope,
};

pub(super) fn create_tables(db: &Connection) -> Result<()> {
    db.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS di_source (
             path TEXT PRIMARY KEY,
             module_file TEXT,
             area TEXT,
             fingerprint BLOB,
             readable INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS di_declaration (
             id INTEGER PRIMARY KEY,
             source TEXT NOT NULL REFERENCES di_source(path) ON DELETE CASCADE,
             line INTEGER NOT NULL,
             kind TEXT NOT NULL,
             name TEXT,
             lookup_key TEXT,
             reverse_key TEXT,
             payload TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS di_by_source ON di_declaration(source);
         CREATE INDEX IF NOT EXISTS di_lookup ON di_declaration(lookup_key);
         CREATE INDEX IF NOT EXISTS di_reverse ON di_declaration(reverse_key);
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
    let stale = {
        let mut stmt = db.prepare("SELECT path, fingerprint FROM di_source")?;
        stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let mut scan = Scan {
        db,
        project,
        magento,
        scope,
        stale,
    };
    scan.file(&magento.join(PRIMARY_DI_PATH), None, "global")?;
    for root in roots.keys() {
        if started.elapsed() >= timeout {
            return Ok(false);
        }
        let etc = root.join("etc");
        let module = relative(project, &etc.join("module.xml"))?;
        let owner = Some(module.as_str());
        let areas = match config_areas(project, magento, &etc, scope) {
            Ok(Some(areas)) => areas,
            Ok(None) => continue,
            Err(error) => {
                scan.update(&etc, owner, None, Err(error))?;
                continue;
            }
        };
        scan.file(&etc.join("di.xml"), owner, "global")?;
        for area in areas {
            if started.elapsed() >= timeout {
                return Ok(false);
            }
            match area {
                Ok(area) => scan.file(&etc.join(&area).join("di.xml"), owner, &area)?,
                Err(error) => {
                    scan.update(&etc, owner, None, Err(error))?;
                    break;
                }
            }
        }
    }
    for path in scan.stale.into_keys() {
        db.execute("DELETE FROM di_source WHERE path = ?1", [path])?;
    }
    Ok(started.elapsed() < timeout)
}

struct Scan<'a> {
    db: &'a Connection,
    project: &'a Path,
    magento: &'a Path,
    scope: &'a Scope,
    stale: BTreeMap<String, Option<Vec<u8>>>,
}

impl Scan<'_> {
    fn file(&mut self, path: &Path, module: Option<&str>, area: &str) -> Result<()> {
        let bytes = match source_target(self.project, self.magento, path, self.scope) {
            Ok(Some(target)) if target.is_file() => read_limited(&target, MAX_SOURCE_BYTES),
            Ok(_) => return Ok(()),
            Err(error) => Err(error),
        };
        self.update(path, module, Some(area), bytes)
    }

    fn update(
        &mut self,
        path: &Path,
        module: Option<&str>,
        area: Option<&str>,
        bytes: io::Result<Vec<u8>>,
    ) -> Result<()> {
        let path = relative(self.project, path)?;
        let fingerprint = bytes
            .as_ref()
            .ok()
            .map(|bytes| Sha256::digest(bytes).to_vec());
        let previous = self.stale.remove(&path);
        if fingerprint.is_some() && previous.as_ref() == Some(&fingerprint) {
            return Ok(());
        }
        let declarations = bytes.ok().and_then(|bytes| di::parse(&bytes).ok());
        self.db
            .execute("DELETE FROM di_source WHERE path = ?1", [&path])?;
        self.db.execute(
            "INSERT INTO di_source VALUES (?1, ?2, ?3, ?4, ?5)",
            params![path, module, area, fingerprint, declarations.is_some()],
        )?;
        let mut insert = self.db.prepare_cached(
            "INSERT INTO di_declaration (source, line, kind, name, lookup_key, reverse_key, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for (line, row) in declarations.into_iter().flatten() {
            let (lookup, reverse) = row.lookups();
            if lookup.is_some() || reverse.is_some() {
                insert.execute(params![
                    path,
                    line,
                    row.kind(),
                    row.name(),
                    lookup,
                    reverse,
                    serde_json::to_string(&row)?
                ])?;
            }
        }
        Ok(())
    }
}

pub(super) fn query(db: &Connection, key: &str) -> Result<(Vec<Record>, Vec<Source>)> {
    let mut stmt = db.prepare_cached(
        "WITH matches(id, role) AS (
             SELECT id, CASE kind WHEN 'preference' THEN 'for' END
               FROM di_declaration WHERE lookup_key = ?1
             UNION
             SELECT id, CASE kind WHEN 'preference' THEN 'type' END
               FROM di_declaration WHERE reverse_key = ?1
         )
         SELECT s.path, s.area,
                (SELECT m.name FROM module m WHERE m.source = s.module_file ORDER BY m.start_byte LIMIT 1),
                d.id, d.line, q.role, d.payload
         FROM matches q JOIN di_declaration d ON d.id = q.id JOIN di_source s ON s.path = d.source
         ORDER BY s.path, d.line, d.kind, q.role, d.name, d.id",
    )?;
    let mut rows = stmt.query([key])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let payload: String = row.get(6)?;
        records.push(Record {
            id: row.get(3)?,
            source: read_source(row)?,
            line: row.get(4)?,
            role: row.get(5)?,
            declaration: serde_json::from_str(&payload)?,
        });
    }
    Ok((records, unreadable(db, false, false)?))
}

pub(super) fn plugin_declarations(
    db: &Connection,
    subjects: &[String],
    effective: bool,
) -> Result<(Vec<Record>, Vec<Source>)> {
    let mut stmt = db.prepare_cached(
        "SELECT s.path, CASE WHEN s.module_file IS NULL THEN 'primary' ELSE s.area END,
                (SELECT m.name FROM module m WHERE m.source=s.module_file ORDER BY m.start_byte LIMIT 1),
                d.id, d.line, d.payload
         FROM di_declaration d JOIN di_source s ON s.path=d.source
         WHERE d.lookup_key=?1 AND d.kind='plugin'
         ORDER BY s.path,d.line,d.id",
    )?;
    let mut records = Vec::new();
    for subject in subjects {
        let mut rows = stmt.query([subject])?;
        while let Some(row) = rows.next()? {
            let payload: String = row.get(5)?;
            records.push(Record {
                id: row.get(3)?,
                source: read_source(row)?,
                line: row.get(4)?,
                role: None,
                declaration: serde_json::from_str(&payload)?,
            });
        }
    }
    Ok((records, unreadable(db, effective, true)?))
}

fn unreadable(db: &Connection, effective: bool, primary: bool) -> Result<Vec<Source>> {
    let mut stmt = db.prepare_cached(
        "SELECT s.path, CASE WHEN ?2 AND s.module_file IS NULL THEN 'primary' ELSE s.area END,
                (SELECT m.name FROM module m WHERE m.source = s.module_file ORDER BY m.start_byte LIMIT 1)
         FROM di_source s
         WHERE NOT s.readable OR (?1 AND EXISTS (
             SELECT 1 FROM source m WHERE m.path = s.module_file AND m.status != 'ok'
         ))
         ORDER BY s.path",
    )?;
    Ok(stmt
        .query_map([effective, primary], read_source)?
        .collect::<rusqlite::Result<_>>()?)
}

fn read_source(row: &rusqlite::Row<'_>) -> rusqlite::Result<Source> {
    Ok(Source {
        path: row.get(0)?,
        area: row.get(1)?,
        module: row.get(2)?,
    })
}
