use std::{collections::BTreeMap, path::Path};

use anyhow::Result;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use crate::{
    discovery::{MAX_SOURCE_BYTES, read_limited},
    js_config::{self, Asset, Evidence, FileKind, Incomplete, Parsers, Record, Usage},
    ui_template,
    view_sources::{Inventory, Location, Source},
};

// Bump this when extraction changes so an existing index reparses unchanged sources.
const EVIDENCE_VERSION: &[u8] = b"js-evidence-v2\0";

pub(super) fn create_tables(db: &Connection) -> Result<()> {
    db.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS js_source (
             path TEXT PRIMARY KEY, area TEXT, module_file TEXT, module_hint TEXT, theme TEXT,
             web_path TEXT, fallback_root TEXT, is_script INTEGER NOT NULL,
             directory INTEGER NOT NULL, fingerprint BLOB, complete INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS js_web_path ON js_source(web_path) WHERE is_script;
         CREATE TABLE IF NOT EXISTS js_evidence (
             id INTEGER PRIMARY KEY,
             source TEXT NOT NULL REFERENCES js_source(path) ON DELETE CASCADE,
             section INTEGER NOT NULL, kind TEXT NOT NULL, sort_key TEXT NOT NULL,
             sort_second TEXT NOT NULL, search_key TEXT NOT NULL, line INTEGER NOT NULL,
             payload TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS js_evidence_source ON js_evidence(source);
         COMMIT;",
    )?;
    Ok(())
}

#[derive(Default)]
struct Input<'a> {
    target: Option<&'a Path>,
    location: Option<&'a Location>,
    asset: Option<&'a str>,
    fallback: Option<&'a str>,
    kind: Option<FileKind>,
}

fn inputs(views: &Inventory) -> BTreeMap<&str, Input<'_>> {
    let mut inputs = BTreeMap::new();
    for (kind, sources) in [
        (FileKind::Xml, &views.layouts),
        (FileKind::Xml, &views.components),
        (FileKind::RequireJs, &views.requirejs),
    ] {
        for (path, file) in sources {
            inputs.insert(
                path.as_str(),
                Input {
                    target: file.target.as_deref(),
                    location: Some(&file.location),
                    kind: (kind == FileKind::RequireJs || file.name.is_some()).then_some(kind),
                    ..Input::default()
                },
            );
        }
    }
    for (kind, sources) in [
        (FileKind::Html, &views.templates.files),
        (FileKind::JavaScript, &views.templates.scripts),
    ] {
        for (path, file) in sources {
            let asset = (kind == FileKind::JavaScript).then_some(file.web_path.as_str());
            let kind = if asset.is_some() && path.ends_with("/requirejs-config.js") {
                FileKind::RequireJs
            } else {
                kind
            };
            inputs.insert(
                path.as_str(),
                Input {
                    target: Some(&file.target),
                    location: Some(&file.location),
                    asset,
                    fallback: file.fallback_root.as_deref(),
                    kind: Some(kind),
                },
            );
        }
    }
    for path in &views.templates.incomplete {
        inputs.entry(path).or_default();
    }
    inputs
}

pub(super) fn reconcile(
    db: &Connection,
    views: &Inventory,
    expired: impl Fn() -> bool,
) -> Result<bool> {
    let mut previous = db.prepare_cached("SELECT path, fingerprint, complete FROM js_source")?;
    let mut stale: BTreeMap<String, (Option<Vec<u8>>, bool)> = previous
        .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
        .collect::<rusqlite::Result<_>>()?;
    let mut insert_source = db.prepare_cached(
        "INSERT INTO js_source VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT(path) DO UPDATE SET area=excluded.area, module_file=excluded.module_file,
            module_hint=excluded.module_hint, theme=excluded.theme, web_path=excluded.web_path,
            fallback_root=excluded.fallback_root, is_script=excluded.is_script,
            directory=excluded.directory, fingerprint=excluded.fingerprint, complete=excluded.complete
         WHERE js_source.area IS NOT excluded.area OR js_source.module_file IS NOT excluded.module_file
            OR js_source.module_hint IS NOT excluded.module_hint OR js_source.theme IS NOT excluded.theme
            OR js_source.web_path IS NOT excluded.web_path OR js_source.fallback_root IS NOT excluded.fallback_root
            OR js_source.is_script IS NOT excluded.is_script OR js_source.directory IS NOT excluded.directory
            OR js_source.fingerprint IS NOT excluded.fingerprint OR js_source.complete IS NOT excluded.complete",
    )?;
    let mut insert_fact = db.prepare_cached(
        "INSERT INTO js_evidence (source,section,kind,sort_key,sort_second,search_key,line,payload)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
    )?;
    let mut parsers = Parsers::new()?;
    let mut delete_facts = db.prepare_cached("DELETE FROM js_evidence WHERE source=?1")?;
    let missing = Location::default();
    for (path, input) in inputs(views) {
        if expired() {
            return Ok(false);
        }
        let bytes = input
            .target
            .and_then(|path| read_limited(path, MAX_SOURCE_BYTES).ok());
        let fingerprint = bytes.as_ref().map(|bytes| {
            Sha256::new_with_prefix(EVIDENCE_VERSION)
                .chain_update(bytes)
                .finalize()
                .to_vec()
        });
        let previous = stale.remove(path);
        let unchanged = previous
            .as_ref()
            .is_some_and(|(old, _)| *old == fingerprint);
        let extracted = if unchanged {
            None
        } else {
            bytes
                .zip(input.kind)
                .and_then(|(bytes, kind)| js_config::parse(&mut parsers, &bytes, kind, &expired))
        };
        let complete = if unchanged {
            previous.is_some_and(|(_, complete)| complete)
        } else {
            extracted
                .as_ref()
                .is_some_and(|extracted| extracted.complete)
        };
        let location = input.location.unwrap_or(&missing);
        insert_source.execute(params![
            path,
            location.area,
            location.module_file,
            location.module_hint,
            location.theme,
            input.asset,
            input.fallback,
            input.asset.is_some(),
            input.kind.is_none(),
            fingerprint,
            complete
        ])?;
        if unchanged {
            continue;
        }
        delete_facts.execute([path])?;
        if let Some(extracted) = extracted {
            let mut seen = std::collections::BTreeSet::new();
            for (line, evidence) in extracted.facts {
                let (kind, key, second) = evidence.order();
                if let Evidence::Usage {
                    kind,
                    value,
                    component_name,
                    component_js,
                } = &evidence
                {
                    let position = if *kind == Usage::KnockoutTemplate {
                        0
                    } else {
                        line
                    };
                    if !seen.insert((
                        kind.name(),
                        value.clone(),
                        position,
                        component_name.clone(),
                        component_js.clone(),
                    )) {
                        continue;
                    }
                }
                insert_fact.execute(params![
                    path,
                    evidence.group(),
                    kind,
                    key,
                    second,
                    evidence.search(),
                    line,
                    serde_json::to_string(&evidence)?
                ])?;
            }
        }
    }
    let mut delete = db.prepare_cached("DELETE FROM js_source WHERE path=?1")?;
    for path in stale.into_keys() {
        delete.execute([path])?;
    }
    Ok(!expired())
}

pub(super) fn query(db: &Connection, key: &str) -> Result<(Vec<Record>, Vec<Incomplete>)> {
    let mut read = db.prepare_cached(
        "WITH sources AS (
             SELECT s.*, coalesce(
                 (SELECT m.name FROM module m WHERE m.source=s.module_file ORDER BY m.start_byte LIMIT 1), s.module_hint
             ) AS owner
             FROM js_source s
         ), candidates AS (
             SELECT s.path, s.area, s.owner, d.line, d.payload, d.search_key, d.kind,
                 CASE WHEN s.is_script AND s.owner IS NOT NULL
                 THEN s.owner || '/' || substr(s.web_path, 1, length(s.web_path)-3) END AS component,
                 d.section, d.sort_key, d.sort_second, d.id
             FROM js_evidence d JOIN sources s ON d.source=s.path
         )
         SELECT path, area, owner, line, payload, component FROM candidates
         WHERE instr(search_key, ?1)>0 OR (
             kind IN ('ui_component_declaration','ui_template_declaration') AND instr(lower(component),?1)>0
         )
         ORDER BY section, kind, sort_key, sort_second, path, line, id",
    )?;
    let mut rows = read.query([key])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let payload: String = row.get(4)?;
        records.push(Record {
            source: read_source(row)?,
            line: row.get(3)?,
            evidence: serde_json::from_str(&payload)?,
            file_component: row.get(5)?,
        });
    }
    let mut stmt = db.prepare_cached(
        "SELECT s.path, s.area, coalesce(
            (SELECT m.name FROM module m WHERE m.source=s.module_file ORDER BY m.start_byte LIMIT 1), s.module_hint
         ), s.directory
         FROM js_source s WHERE NOT s.complete ORDER BY s.path",
    )?;
    let incomplete = stmt
        .query_map([], |row| {
            Ok(Incomplete {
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

pub(super) fn asset_paths(db: &Connection, asset: Asset, alias: &str) -> Result<Vec<String>> {
    if asset == Asset::Template {
        let Ok(request) = ui_template::Request::parse(alias) else {
            return Ok(Vec::new());
        };
        return Ok(super::ui_template::matching_paths(db, &request, -1)?.0);
    }
    // RequireJS plugin references and URLs do not identify a local JS module.
    let alias = alias.trim();
    if alias.contains(['!', ':', '\\'])
        || alias.starts_with('/')
        || alias.len() > 4096
        || alias.chars().any(char::is_control)
        || alias.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Ok(Vec::new());
    }
    let javascript_path = |relative: &str| {
        if relative.ends_with(".js") {
            relative.to_owned()
        } else {
            format!("{relative}.js")
        }
    };
    if let Some((module, relative)) = ui_template::qualified(alias) {
        let path = javascript_path(relative);
        let (app_code, vendor) = ui_template::fallback_roots(module);
        let mut stmt = db.prepare_cached(
            "WITH matches AS (
                 SELECT s.path, (s.theme IS NOT NULL AND s.module_hint=?2) AS theme,
                     s.fallback_root IN (?3,?4) AS fallback,
                     EXISTS (SELECT 1 FROM module m WHERE m.source=s.module_file AND m.name=?2) AS registered
                 FROM js_source s WHERE s.is_script AND s.web_path=?1
             )
             SELECT path FROM matches
             WHERE theme OR registered OR (fallback AND NOT EXISTS (SELECT 1 FROM matches WHERE registered))
             ORDER BY path",
        )?;
        let rows = stmt.query_map(params![path, module, app_code, vendor], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    } else {
        let path = javascript_path(alias);
        let mut stmt = db.prepare_cached(
            "SELECT path FROM js_source
             WHERE is_script AND web_path=?1 AND module_file IS NULL AND module_hint IS NULL
             ORDER BY path",
        )?;
        let rows = stmt.query_map([path], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
