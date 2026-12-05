use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use crate::{
    discovery::{MAX_SOURCE_BYTES, read_limited},
    layout::{self, Entity, Kind, Record},
    view_sources::{File, Source},
};

pub(super) fn create_tables(db: &Connection) -> Result<()> {
    db.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS layout_source (
             path TEXT PRIMARY KEY,
             module_file TEXT,
             module_hint TEXT,
             area TEXT,
             theme TEXT,
             override_origin TEXT,
             fingerprint BLOB,
             readable INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS layout_entity (
             source TEXT NOT NULL REFERENCES layout_source(path) ON DELETE CASCADE,
             kind INTEGER NOT NULL,
             name TEXT NOT NULL,
             lookup_key TEXT NOT NULL,
             position INTEGER NOT NULL,
             line INTEGER,
             first TEXT,
             second TEXT,
             PRIMARY KEY (source, position)
         );
         COMMIT;",
    )?;
    Ok(())
}

pub(super) fn reconcile(
    db: &Connection,
    inventory: BTreeMap<String, File>,
    expired: impl Fn() -> bool,
) -> Result<bool> {
    let mut stale = {
        let mut stmt = db.prepare("SELECT path, fingerprint FROM layout_source")?;
        stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?
    };
    let mut insert = db.prepare_cached(
        "INSERT INTO layout_entity (source, kind, name, lookup_key, position, line, first, second)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for (path, file) in inventory {
        if expired() {
            return Ok(false);
        }
        let bytes = file
            .target
            .as_deref()
            .and_then(|target| read_limited(target, MAX_SOURCE_BYTES).ok());
        let fingerprint = bytes.as_ref().map(|bytes| Sha256::digest(bytes).to_vec());
        let previous = stale.remove(&path);
        let location = file.location;
        if fingerprint.is_some() && previous.as_ref() == Some(&fingerprint) {
            db.execute(
                "UPDATE layout_source SET module_file=?2, module_hint=?3, area=?4, theme=?5, override_origin=?6
                 WHERE path=?1 AND (module_file IS NOT ?2 OR module_hint IS NOT ?3 OR area IS NOT ?4
                                    OR theme IS NOT ?5 OR override_origin IS NOT ?6)",
                params![path, location.module_file, location.module_hint, location.area, location.theme, location.override_origin],
            )?;
            continue;
        }
        let declarations = bytes.and_then(|bytes| layout::parse(&bytes).ok());
        db.execute("DELETE FROM layout_source WHERE path = ?1", [&path])?;
        db.execute(
            "INSERT INTO layout_source VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                path,
                location.module_file,
                location.module_hint,
                location.area,
                location.theme,
                location.override_origin,
                fingerprint,
                declarations.is_some()
            ],
        )?;
        // A filename still identifies the handle when its XML cannot be parsed.
        let entities = file
            .name
            .map(Entity::handle)
            .into_iter()
            .chain(declarations.into_iter().flatten());
        for entity in entities {
            insert.execute(params![
                path,
                entity.kind.index(),
                entity.name,
                entity.name.to_lowercase(),
                entity.offset,
                entity.line,
                entity.first,
                entity.second
            ])?;
        }
    }
    for path in stale.into_keys() {
        db.execute("DELETE FROM layout_source WHERE path = ?1", [path])?;
    }
    Ok(!expired())
}

pub(super) fn query(db: &Connection, key: &str) -> Result<(Vec<Record>, Vec<Source>)> {
    let mut stmt = db.prepare_cached(
        "SELECT s.path, s.area, coalesce(
              (SELECT m.name FROM module m WHERE m.source = s.module_file ORDER BY m.start_byte LIMIT 1), s.module_hint
         ), d.kind, d.name, d.position, d.line, d.first, d.second
         FROM layout_entity d JOIN layout_source s ON s.path = d.source
         WHERE instr(d.lookup_key, ?1) > 0
         ORDER BY d.kind,
           CASE WHEN d.kind = 0 OR d.lookup_key = ?1 THEN 0 WHEN instr(d.lookup_key, ?1) = 1 THEN 1 ELSE 2 END,
           CASE WHEN d.kind = 0 THEN d.name ELSE d.lookup_key END, d.name, s.path, d.position",
    )?;
    let records = stmt
        .query_map([key], |row| {
            let kind: usize = row.get(3)?;
            Ok(Record {
                source: read_source(row)?,
                entity: Entity {
                    kind: Kind::from_index(kind)
                        .ok_or(rusqlite::Error::IntegralValueOutOfRange(3, kind as i64))?,
                    name: row.get(4)?,
                    offset: row.get(5)?,
                    line: row.get(6)?,
                    first: row.get(7)?,
                    second: row.get(8)?,
                },
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = db.prepare_cached(
        "SELECT s.path, s.area, coalesce(
              (SELECT m.name FROM module m WHERE m.source = s.module_file ORDER BY m.start_byte LIMIT 1), s.module_hint
         )
         FROM layout_source s
         WHERE NOT s.readable
         ORDER BY s.path",
    )?;
    let incomplete = stmt
        .query_map([], read_source)?
        .collect::<rusqlite::Result<_>>()?;
    Ok((records, incomplete))
}

fn read_source(row: &rusqlite::Row<'_>) -> rusqlite::Result<Source> {
    Ok(Source {
        path: row.get(0)?,
        area: row.get(1)?,
        module: row.get(2)?,
    })
}
