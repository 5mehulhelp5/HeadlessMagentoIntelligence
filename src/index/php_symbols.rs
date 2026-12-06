use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use rusqlite::{CachedStatement, Connection, params};
use sha2::{Digest, Sha256};

use crate::{
    discovery::{MAX_SOURCE_BYTES, read_limited, relative, source_target},
    exclusions::Scope,
    php::symbols::{Located, PhpParser},
};

pub(super) fn create_tables(db: &Connection) -> Result<()> {
    db.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS php_source (
             path TEXT PRIMARY KEY, fingerprint BLOB, readable INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS php_symbol (
             source TEXT NOT NULL REFERENCES php_source(path) ON DELETE CASCADE,
             lookup TEXT NOT NULL, payload TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS php_symbol_lookup ON php_symbol(lookup);
         CREATE INDEX IF NOT EXISTS php_symbol_source ON php_symbol(source);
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
    expired: impl Fn() -> bool,
) -> Result<bool> {
    let mut previous = db.prepare_cached("SELECT path, fingerprint FROM php_source")?;
    let mut stale: BTreeMap<String, Option<Vec<u8>>> = previous
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut scan = Scan {
        project,
        stale: &mut stale,
        parser: PhpParser::new()?,
        delete: db.prepare_cached("DELETE FROM php_source WHERE path=?1")?,
        source: db.prepare_cached("INSERT INTO php_source VALUES (?1,?2,?3)")?,
        symbol: db.prepare_cached("INSERT INTO php_symbol VALUES (?1,?2,?3)")?,
    };
    let module_file = relative(project, &magento.join("etc/module.xml"))?;
    let root_module: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM module WHERE source=?1)",
        [module_file],
        |row| row.get(0),
    )?;
    let roots = if root_module {
        vec![magento.to_owned()]
    } else {
        roots
            .keys()
            .filter(|root| root.as_path() != magento)
            .cloned()
            .chain([magento.join("lib/internal")])
            .collect()
    };
    let mut stack: Vec<_> = roots.into_iter().map(Visit::Enter).collect();
    let editable_root = magento.join("app/code");
    let mut ancestors = BTreeSet::new();
    let mut files = BTreeMap::<PathBuf, PathBuf>::new();
    let mut unreadable = BTreeSet::new();
    while let Some(visit) = stack.pop() {
        if expired() {
            return Ok(false);
        }
        let path = match visit {
            Visit::Enter(path) => path,
            Visit::Leave(target) => {
                ancestors.remove(&target);
                continue;
            }
        };
        let target = match source_target(project, magento, &path, scope) {
            Ok(Some(target)) => target,
            Ok(None) => continue,
            Err(_) => {
                unreadable.insert(path.clone());
                continue;
            }
        };
        if target.is_dir() {
            if !ancestors.insert(target.clone()) {
                continue;
            }
            let entries = fs::read_dir(&target);
            stack.push(Visit::Leave(target));
            let Ok(entries) = entries else {
                unreadable.insert(path.clone());
                continue;
            };
            for entry in entries {
                if expired() {
                    return Ok(false);
                }
                let Ok(entry) = entry else {
                    unreadable.insert(path.clone());
                    continue;
                };
                let name = entry.file_name();
                if name.to_str().is_some()
                    && (php_file(Path::new(&name))
                        || !matches!(entry.file_type(), Ok(kind) if !kind.is_dir() && !kind.is_symlink()))
                {
                    stack.push(Visit::Enter(path.join(name)));
                }
            }
        } else if php_file(&path) && target.is_file() {
            // Prefer a real in-scope path for navigation, then a stable logical alias.
            match files.entry(target) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(path);
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    let canonical = entry.key();
                    let priority = |logical: &Path| {
                        (logical != canonical, !logical.starts_with(&editable_root))
                    };
                    let current = entry.get();
                    if (priority(&path), &path) < (priority(current), current) {
                        entry.insert(path);
                    }
                }
            }
        }
    }
    for path in unreadable {
        if expired() {
            return Ok(false);
        }
        scan.update(&path, None, &expired)?;
    }
    for (target, path) in files {
        if expired() {
            return Ok(false);
        }
        scan.update(
            &path,
            read_limited(&target, MAX_SOURCE_BYTES).ok(),
            &expired,
        )?;
    }
    drop(scan);
    let mut delete = db.prepare_cached("DELETE FROM php_source WHERE path=?1")?;
    for path in stale.into_keys() {
        if expired() {
            return Ok(false);
        }
        delete.execute([path])?;
    }
    Ok(!expired())
}

fn php_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("php"))
}

enum Visit {
    Enter(PathBuf),
    Leave(PathBuf),
}

struct Scan<'a> {
    project: &'a Path,
    stale: &'a mut BTreeMap<String, Option<Vec<u8>>>,
    parser: PhpParser,
    delete: CachedStatement<'a>,
    source: CachedStatement<'a>,
    symbol: CachedStatement<'a>,
}

impl Scan<'_> {
    fn update(
        &mut self,
        path: &Path,
        bytes: Option<Vec<u8>>,
        expired: &dyn Fn() -> bool,
    ) -> Result<()> {
        let path = relative(self.project, path)?;
        let fingerprint = bytes.as_ref().map(|bytes| {
            Sha256::new_with_prefix(b"php-symbols-v2\0")
                .chain_update(bytes)
                .finalize()
                .to_vec()
        });
        if self.stale.remove(&path).as_ref() == Some(&fingerprint) {
            return Ok(());
        }
        let symbols = bytes
            .as_deref()
            .and_then(|bytes| self.parser.parse(bytes, expired));
        self.delete.execute([&path])?;
        self.source
            .execute(params![path, fingerprint, symbols.is_some()])?;
        for symbol in symbols.into_iter().flatten() {
            self.symbol.execute(params![
                path,
                symbol.name.to_ascii_lowercase(),
                serde_json::to_string(&symbol)?
            ])?;
        }
        Ok(())
    }
}

pub(super) fn lookup(db: &Connection, key: &str) -> Result<Vec<Located>> {
    let mut stmt = db.prepare_cached(
        "SELECT source,payload FROM php_symbol WHERE lookup=?1 ORDER BY source,rowid",
    )?;
    let mut rows = stmt.query([key])?;
    let mut symbols = Vec::new();
    while let Some(row) = rows.next()? {
        let payload: String = row.get(1)?;
        symbols.push(Located {
            path: row.get(0)?,
            symbol: serde_json::from_str(&payload)?,
        });
    }
    Ok(symbols)
}

pub(super) fn unreadable(db: &Connection) -> Result<Vec<String>> {
    let mut stmt =
        db.prepare_cached("SELECT path FROM php_source WHERE NOT readable ORDER BY path")?;
    Ok(stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}
