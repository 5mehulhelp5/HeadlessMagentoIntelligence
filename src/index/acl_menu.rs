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
    acl_menu::{self, Declaration, Kind, Record, Source, TreeNode},
    discovery::{MAX_SOURCE_BYTES, config_areas, read_limited, relative, source_target},
    exclusions::Scope,
};

pub(super) fn create_tables(db: &Connection) -> Result<()> {
    db.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS acl_menu_source (
             path TEXT PRIMARY KEY,
             module_file TEXT NOT NULL,
             area TEXT,
             fingerprint BLOB,
             complete INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS acl_menu_declaration (
             source TEXT NOT NULL REFERENCES acl_menu_source(path) ON DELETE CASCADE,
             position INTEGER NOT NULL,
             kind INTEGER NOT NULL,
             identifier TEXT NOT NULL,
             lookup_key TEXT NOT NULL,
             line INTEGER NOT NULL,
             title TEXT,
             ancestor INTEGER CHECK (ancestor < position),
             resource TEXT,
             parent TEXT,
             action TEXT,
             PRIMARY KEY (source, position)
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
    let stale = {
        let mut stmt = db.prepare("SELECT path, fingerprint FROM acl_menu_source")?;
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
    for root in roots.keys() {
        if started.elapsed() >= timeout {
            return Ok(false);
        }
        let etc = root.join("etc");
        let owner = relative(project, &etc.join("module.xml"))?;
        let areas = match config_areas(project, magento, &etc, scope) {
            Ok(Some(areas)) => areas,
            Ok(None) => continue,
            Err(error) => {
                scan.update(&etc, &owner, None, Err(error), Kind::Resource)?;
                continue;
            }
        };
        scan.file(&etc.join("acl.xml"), &owner, "global", Kind::Resource)?;
        for area in areas {
            if started.elapsed() >= timeout {
                return Ok(false);
            }
            let area = match area {
                Ok(area) => area,
                Err(error) => {
                    scan.update(&etc, &owner, None, Err(error), Kind::Resource)?;
                    break;
                }
            };
            let directory = etc.join(&area);
            scan.file(&directory.join("acl.xml"), &owner, &area, Kind::Resource)?;
            if area == "adminhtml" {
                scan.file(&directory.join("menu.xml"), &owner, &area, Kind::Menu)?;
            }
        }
    }
    for path in scan.stale.into_keys() {
        db.execute("DELETE FROM acl_menu_source WHERE path = ?1", [path])?;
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
    fn file(&mut self, path: &Path, owner: &str, area: &str, kind: Kind) -> Result<()> {
        let bytes = match source_target(self.project, self.magento, path, self.scope) {
            Ok(Some(target)) if target.is_file() => read_limited(&target, MAX_SOURCE_BYTES),
            Ok(_) => return Ok(()),
            Err(error) => Err(error),
        };
        self.update(path, owner, Some(area), bytes, kind)
    }

    fn update(
        &mut self,
        path: &Path,
        owner: &str,
        area: Option<&str>,
        bytes: io::Result<Vec<u8>>,
        kind: Kind,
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
        let parsed = bytes
            .ok()
            .and_then(|bytes| acl_menu::parse(&bytes, kind).ok());
        self.db
            .execute("DELETE FROM acl_menu_source WHERE path = ?1", [&path])?;
        self.db.execute(
            "INSERT INTO acl_menu_source VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                path,
                owner,
                area,
                fingerprint,
                parsed.as_ref().is_some_and(|parsed| parsed.complete)
            ],
        )?;
        let mut insert = self.db.prepare_cached(
            "INSERT INTO acl_menu_declaration VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        for entry in parsed.into_iter().flat_map(|parsed| parsed.declarations) {
            insert.execute(params![
                path,
                entry.position,
                kind.code(),
                entry.id,
                entry.id.to_lowercase(),
                entry.line,
                entry.title,
                entry.ancestor,
                entry.resource,
                entry.parent,
                entry.action
            ])?;
        }
        Ok(())
    }
}

pub(super) fn query(db: &Connection, key: &str) -> Result<(Vec<Record>, Vec<Source>)> {
    let mut stmt = db.prepare_cached(
        "SELECT s.path, s.area,
                (SELECT m.name FROM module m WHERE m.source = s.module_file ORDER BY m.start_byte LIMIT 1),
                d.kind, d.identifier, d.line, d.position, d.title, d.ancestor, d.resource, d.parent, d.action, s.fingerprint
         FROM acl_menu_declaration d JOIN acl_menu_source s ON s.path = d.source
         WHERE instr(d.lookup_key, ?1) > 0
         ORDER BY d.kind, CASE WHEN d.lookup_key = ?1 THEN 0 WHEN instr(d.lookup_key, ?1) = 1 THEN 1 ELSE 2 END,
                  d.lookup_key, d.identifier, s.path, CASE WHEN d.kind = 0 THEN coalesce(d.title, '') ELSE coalesce(d.title, '-') END,
                  coalesce(d.parent, '-'), d.line, d.position",
    )?;
    let records = stmt
        .query_map([key], |row| {
            let code: u8 = row.get(3)?;
            let kind = Kind::from_code(code)
                .ok_or(rusqlite::Error::IntegralValueOutOfRange(3, code.into()))?;
            Ok(Record {
                source: read_source(row)?,
                declaration: Declaration {
                    kind,
                    id: row.get(4)?,
                    line: row.get(5)?,
                    position: row.get(6)?,
                    title: row.get(7)?,
                    ancestor: row.get(8)?,
                    resource: row.get(9)?,
                    parent: row.get(10)?,
                    action: row.get(11)?,
                },
                fingerprint: row.get(12)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = db.prepare_cached(
        "SELECT s.path, s.area,
                (SELECT m.name FROM module m WHERE m.source = s.module_file ORDER BY m.start_byte LIMIT 1)
         FROM acl_menu_source s
         WHERE NOT s.complete
         ORDER BY s.path",
    )?;
    let incomplete = stmt
        .query_map([], read_source)?
        .collect::<rusqlite::Result<_>>()?;
    Ok((records, incomplete))
}

pub(super) fn tree(db: &Connection, record: &Record) -> Result<Vec<TreeNode>> {
    if record.declaration.kind == Kind::Menu {
        return Ok(Vec::new());
    }
    let mut stmt = db.prepare_cached(
        "WITH RECURSIVE tree(identifier, title, ancestor, distance) AS (
             SELECT identifier, title, ancestor, 0
               FROM acl_menu_declaration WHERE source = ?1 AND position = ?2
             UNION ALL
             SELECT d.identifier, d.title, d.ancestor, tree.distance + 1
               FROM tree JOIN acl_menu_declaration d
                 ON d.source = ?1 AND d.position = tree.ancestor
         )
         SELECT identifier, title FROM tree ORDER BY distance DESC",
    )?;
    Ok(stmt
        .query_map(
            params![record.source.path, record.declaration.position],
            |row| {
                Ok(TreeNode {
                    id: row.get(0)?,
                    title: row.get(1)?,
                })
            },
        )?
        .collect::<rusqlite::Result<_>>()?)
}

fn read_source(row: &rusqlite::Row<'_>) -> rusqlite::Result<Source> {
    Ok(Source {
        path: row.get(0)?,
        area: row.get(1)?,
        module: row.get(2)?,
    })
}
