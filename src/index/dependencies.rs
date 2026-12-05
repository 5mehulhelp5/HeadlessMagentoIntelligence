use std::{
    io,
    path::{Path, PathBuf},
};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    dependencies::{self, COVERAGE, DETAIL_LIMIT, Input, MAX_BYTES, MAX_EDGES, MAX_FILES, Request},
    discovery::{read_limited, source_target},
    exclusions::Scope,
};

pub(super) fn create_tables(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS dependency_file (
             source TEXT PRIMARY KEY REFERENCES source(path) ON DELETE CASCADE,
             fingerprint BLOB NOT NULL,
             budget INTEGER NOT NULL,
             edges INTEGER NOT NULL,
             composer INTEGER NOT NULL,
             bounded INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS dependency_declaration (
             id INTEGER PRIMARY KEY,
             file TEXT NOT NULL REFERENCES dependency_file(source) ON DELETE CASCADE,
             name TEXT NOT NULL,
             package TEXT,
             payload TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS dependency_module ON dependency_declaration(name, file);
         CREATE INDEX IF NOT EXISTS dependency_package ON dependency_declaration(package, name);
         CREATE TABLE IF NOT EXISTS dependency_edge (
             id INTEGER PRIMARY KEY,
             file TEXT NOT NULL REFERENCES dependency_file(source) ON DELETE CASCADE,
             from_module TEXT NOT NULL,
             kind TEXT NOT NULL,
             target TEXT NOT NULL,
             location_path TEXT NOT NULL,
             source_offset INTEGER NOT NULL,
             payload TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS dependency_from ON dependency_edge(from_module);
         CREATE INDEX IF NOT EXISTS dependency_target ON dependency_edge(target, kind);
         CREATE TABLE IF NOT EXISTS dependency_problem (
             id INTEGER PRIMARY KEY,
             file TEXT NOT NULL REFERENCES dependency_file(source) ON DELETE CASCADE,
             payload TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS dependency_problems_by_file ON dependency_problem(file);
         CREATE INDEX IF NOT EXISTS dependency_declarations_by_file ON dependency_declaration(file);
         CREATE INDEX IF NOT EXISTS dependency_edges_by_file ON dependency_edge(file);
         COMMIT;",
    )?;
    Ok(())
}

pub(super) struct Writer<'a> {
    db: &'a Connection,
    project: &'a Path,
    magento: &'a Path,
    scope: &'a Scope,
    files: usize,
    edges: usize,
    last_source: Option<String>,
}

impl<'a> Writer<'a> {
    pub(super) fn new(
        db: &'a Connection,
        project: &'a Path,
        magento: &'a Path,
        scope: &'a Scope,
    ) -> Self {
        Self {
            db,
            project,
            magento,
            scope,
            files: 0,
            edges: 0,
            last_source: None,
        }
    }

    pub(super) fn update(
        &mut self,
        path: &str,
        root: &str,
        xml: &io::Result<Vec<u8>>,
    ) -> Result<()> {
        if self.files == MAX_FILES || self.edges == MAX_EDGES {
            return Ok(());
        }
        let budget = MAX_EDGES - self.edges;
        let xml = Input::read(xml);
        let composer_path = if root == "." {
            "composer.json".into()
        } else {
            format!("{root}/composer.json")
        };
        let composer = matches!(xml, Input::Data(_))
            .then(|| self.composer(&composer_path))
            .flatten();
        let manifest = composer.as_ref().map_or(Input::Absent, Input::read);
        let mut stamp = Sha256::new();
        xml.fingerprint(&mut stamp);
        manifest.fingerprint(&mut stamp);
        let fingerprint = stamp.finalize().to_vec();
        let previous = self
            .db
            .query_row(
                "SELECT fingerprint, budget, edges, bounded FROM dependency_file WHERE source = ?1",
                [path],
                |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, usize>(1)?,
                        row.get::<_, usize>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )
            .optional()?;
        let edges = if let Some((old, old_budget, edges, bounded)) = previous
            && old == fingerprint
            && if bounded {
                old_budget == budget
            } else {
                edges <= budget
            } {
            edges
        } else {
            let facts = dependencies::facts(root, path, xml, &composer_path, manifest, budget);
            self.db
                .execute("DELETE FROM dependency_file WHERE source = ?1", [path])?;
            self.db.execute(
                "INSERT INTO dependency_file VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    path,
                    fingerprint,
                    budget,
                    facts.edges.len(),
                    facts.composer_present,
                    facts.bounded
                ],
            )?;

            let mut declaration = self.db.prepare_cached(
                "INSERT INTO dependency_declaration (file, name, package, payload) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for row in facts.declarations {
                declaration.execute(params![
                    path,
                    row.name,
                    row.package_name,
                    serde_json::to_string(&row)?
                ])?;
            }
            let mut edge = self.db.prepare_cached(
                "INSERT INTO dependency_edge (file, from_module, kind, target, location_path, source_offset, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for row in &facts.edges {
                edge.execute(params![
                    path,
                    row.from,
                    row.kind,
                    row.target,
                    row.source.path,
                    row.source.start_offset,
                    row.report().to_string()
                ])?;
            }
            let mut problem = self
                .db
                .prepare_cached("INSERT INTO dependency_problem (file, payload) VALUES (?1, ?2)")?;
            for row in facts.problems {
                problem.execute(params![path, serde_json::to_string(&row)?])?;
            }
            facts.edges.len()
        };
        self.files += 1;
        self.edges += edges;
        self.last_source = Some(path.to_owned());
        Ok(())
    }

    fn composer(&self, relative: &str) -> Option<io::Result<Vec<u8>>> {
        let logical: PathBuf = self.project.join(relative);
        match source_target(self.project, self.magento, &logical, self.scope) {
            Ok(Some(target)) if target.is_file() => Some(read_limited(&target, MAX_BYTES as u64)),
            Ok(None)
                if logical
                    .symlink_metadata()
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                None
            }
            Ok(_) => Some(Err(io::ErrorKind::PermissionDenied.into())),
            Err(error) => Some(Err(error)),
        }
    }

    pub(super) fn finish(self) -> Result<()> {
        match self.last_source {
            Some(path) => self
                .db
                .execute("DELETE FROM dependency_file WHERE source > ?1", [path])?,
            None => self.db.execute("DELETE FROM dependency_file", [])?,
        };
        Ok(())
    }
}

pub(super) fn query(db: &Connection, request: &Request<'_>) -> Result<Value> {
    let name = request.name;
    let declaration_count: usize = db.query_row(
        "SELECT count(*) FROM dependency_declaration WHERE name = ?1",
        [name],
        |row| row.get(0),
    )?;
    let declarations = payloads(
        db,
        "SELECT payload FROM dependency_declaration WHERE name = ?1 ORDER BY file, id LIMIT ?2",
        params![name, DETAIL_LIMIT],
    )?;
    let mut statement = db.prepare_cached(
        "WITH packages AS (
             SELECT DISTINCT package FROM dependency_declaration WHERE name = ?1 AND package IS NOT NULL
         ), ids AS (
             SELECT id FROM dependency_edge WHERE ?2 AND from_module = ?1
             UNION
             SELECT id FROM dependency_edge WHERE ?3 AND target = ?1 AND kind = 'sequence_after'
             UNION
             SELECT id FROM dependency_edge
               WHERE ?3 AND target IN (SELECT package FROM packages) AND kind != 'sequence_after'
         )
         SELECT e.payload, e.kind, e.target, e.from_module = ?1,
                CASE WHEN e.kind = 'sequence_after' THEN e.target = ?1
                     ELSE e.target IN (SELECT package FROM packages) END,
                count(*) OVER ()
         FROM ids JOIN dependency_edge e ON e.id = ids.id
         ORDER BY e.from_module, e.kind, e.target, e.location_path, e.source_offset, e.id LIMIT ?4",
    )?;
    let mut rows = statement.query(params![
        name,
        request.direction != "dependents",
        request.direction != "dependencies",
        request.limit
    ])?;
    let mut edges = Vec::new();
    let mut total_edges = 0;
    while let Some(row) = rows.next()? {
        let payload: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let target: String = row.get(2)?;
        let outgoing: bool = row.get(3)?;
        let incoming: bool = row.get(4)?;
        total_edges = row.get::<_, usize>(5)?;
        let mut edge = serde_json::from_str::<Value>(&payload)?;
        edge["direction"] = json!(match (outgoing, incoming) {
            (true, true) => "both",
            (true, false) => "dependency",
            _ => "dependent",
        });
        if kind == "sequence_after" {
            let declared: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM dependency_declaration WHERE name = ?1)",
                [&target],
                |row| row.get(0),
            )?;
            edge["targetDeclared"] = json!(declared);
        } else {
            let mut candidates = db.prepare_cached(
                "SELECT DISTINCT name FROM dependency_declaration WHERE package = ?1 ORDER BY name",
            )?;
            let modules = candidates
                .query_map([&target], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            edge["targetModules"] = json!(modules);
        }
        edges.push(edge);
    }
    let problem_count: usize =
        db.query_row("SELECT count(*) FROM dependency_problem", [], |row| {
            row.get(0)
        })?;
    let problems = payloads(
        db,
        "SELECT payload FROM dependency_problem ORDER BY file, id LIMIT ?1",
        [DETAIL_LIMIT],
    )?;
    let (module_files, composer_files, bounded) = db.query_row(
        "SELECT count(*), coalesce(sum(composer), 0),
                coalesce(max(bounded), 0) OR count(*) < (SELECT count(*) FROM source)
         FROM dependency_file",
        [],
        |row| {
            Ok((
                row.get::<_, usize>(0)?,
                row.get::<_, usize>(1)?,
                row.get::<_, bool>(2)?,
            ))
        },
    )?;
    let truncated = total_edges > request.limit || declaration_count > DETAIL_LIMIT;
    let complete = !bounded && problem_count == 0 && !truncated;
    let status = if !complete {
        "partial"
    } else if declaration_count == 0 {
        "module_not_found"
    } else {
        "ok"
    };
    Ok(json!({
        "queryType":dependencies::NAME,"status":status,"successful":status == "ok","complete":complete,
        "moduleName":name,"direction":request.direction,"moduleFound":declaration_count != 0,
        "declarationCount":declaration_count,"declarations":declarations,"totalEdges":total_edges,
        "returnedEdges":edges.len(),"truncated":truncated,"edges":edges,"problemCount":problem_count,
        "problems":problems,"problemsTruncated":problem_count > DETAIL_LIMIT,
        "scan":{"moduleFiles":module_files,"composerFiles":composer_files,"bounded":bounded,
            "maxModuleFiles":MAX_FILES,"maxFileBytes":MAX_BYTES,"maxEdges":MAX_EDGES},
        "coverage":COVERAGE
    }))
}

fn payloads(db: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Value>> {
    let mut statement = db.prepare_cached(sql)?;
    let fields = statement
        .query_map(args, |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(fields
        .iter()
        .map(|field| serde_json::from_str::<Value>(field))
        .collect::<serde_json::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use crate::exclusions::Policy;

    use super::*;

    #[test]
    fn cached_edges_expand_when_the_remaining_scan_budget_grows() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let scope = Policy::default().scope(&root, &root, &[]);
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
            CREATE TABLE source (path TEXT PRIMARY KEY);
            INSERT INTO source VALUES ('etc/module.xml');
            INSERT INTO source VALUES ('later/etc/module.xml');",
        )
        .unwrap();
        create_tables(&db).unwrap();
        let source = Ok(br#"<config><module name="Example_One"><sequence><module name="Example_Two"/><module name="Example_Three"/></sequence></module></config>"#.to_vec());
        let later = Ok(br#"<config><module name="Example_Later"/></config>"#.to_vec());
        // Limit the first source to one edge during the first reconciliation.
        let mut writer = Writer::new(&db, &root, &root, &scope);
        writer.edges = MAX_EDGES - 1;
        writer.update("etc/module.xml", ".", &source).unwrap();
        writer
            .update("later/etc/module.xml", "later", &later)
            .unwrap();
        writer.finish().unwrap();
        let request = Request {
            name: "Example_One",
            direction: "both",
            limit: 20,
        };
        let report = query(&db, &request).unwrap();
        assert_eq!(report["scan"]["bounded"], true);
        assert_eq!(report["scan"]["moduleFiles"], 1);
        assert_eq!(report["totalEdges"], 1);

        // A subsequent snapshot has more room. Recover the omitted edge and declaration.
        let mut writer = Writer::new(&db, &root, &root, &scope);
        writer.update("etc/module.xml", ".", &source).unwrap();
        writer
            .update("later/etc/module.xml", "later", &later)
            .unwrap();
        writer.finish().unwrap();
        let report = query(&db, &request).unwrap();
        assert_eq!(report["scan"]["bounded"], false);
        assert_eq!(report["scan"]["moduleFiles"], 2);
        assert_eq!(report["totalEdges"], 2);
    }
}
