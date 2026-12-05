use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use crate::{
    discovery::{MAX_SOURCE_BYTES, read_limited},
    ui_component::{self, Component, IncompleteSource},
    view_sources::{File, Source},
};

pub(super) fn create_tables(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS ui_component_source (
             path TEXT PRIMARY KEY,
             module_file TEXT,
             module_hint TEXT,
             area TEXT,
             theme TEXT,
             name TEXT,
             lookup_key TEXT,
             root_tag TEXT,
             fingerprint BLOB
         );",
    )?;
    Ok(())
}

pub(super) fn reconcile(
    db: &Connection,
    inventory: BTreeMap<String, File>,
    expired: impl Fn() -> bool,
) -> Result<bool> {
    let mut stale = {
        let mut stmt = db.prepare("SELECT path, fingerprint FROM ui_component_source")?;
        stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?
    };
    let mut store = db.prepare_cached(
        "INSERT INTO ui_component_source VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(path) DO UPDATE SET module_file=excluded.module_file, module_hint=excluded.module_hint,
           area=excluded.area, theme=excluded.theme, name=excluded.name, lookup_key=excluded.lookup_key,
           root_tag=excluded.root_tag, fingerprint=excluded.fingerprint",
    )?;
    let mut update_origin = db.prepare_cached(
        "UPDATE ui_component_source SET module_file=?2, module_hint=?3, area=?4, theme=?5
         WHERE path=?1 AND (module_file IS NOT ?2 OR module_hint IS NOT ?3 OR area IS NOT ?4 OR theme IS NOT ?5)",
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
            update_origin.execute(params![
                path,
                location.module_file,
                location.module_hint,
                location.area,
                location.theme
            ])?;
            continue;
        }
        let root_tag = bytes.as_deref().and_then(ui_component::root_tag);
        let key = file.name.as_deref().map(str::to_lowercase);
        store.execute(params![
            path,
            location.module_file,
            location.module_hint,
            location.area,
            location.theme,
            file.name,
            key,
            root_tag,
            fingerprint
        ])?;
    }
    for path in stale.into_keys() {
        db.execute("DELETE FROM ui_component_source WHERE path = ?1", [path])?;
    }
    Ok(!expired())
}

pub(super) fn query(db: &Connection, key: &str) -> Result<(Vec<Component>, Vec<IncompleteSource>)> {
    let mut stmt = db.prepare_cached(
        "SELECT s.path, s.area, coalesce(
              (SELECT m.name FROM module m WHERE m.source = s.module_file ORDER BY m.start_byte LIMIT 1), s.module_hint
         ), s.name, coalesce(s.root_tag, '-')
         FROM ui_component_source s
         WHERE instr(s.lookup_key, ?1) > 0
         ORDER BY s.name, s.path",
    )?;
    let records = stmt
        .query_map([key], |row| {
            Ok(Component {
                source: read_source(row)?,
                name: row.get(3)?,
                root_tag: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = db.prepare_cached(
        "SELECT s.path, s.area, coalesce(
              (SELECT m.name FROM module m WHERE m.source = s.module_file ORDER BY m.start_byte LIMIT 1), s.module_hint
         ), s.name IS NULL
         FROM ui_component_source s
         WHERE s.root_tag IS NULL AND (s.name IS NULL OR instr(s.lookup_key, ?1) > 0)
         ORDER BY s.path",
    )?;
    let incomplete = stmt
        .query_map([key], |row| {
            Ok(IncompleteSource {
                source: read_source(row)?,
                directory: row.get(3)?,
            })
        })?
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
