use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use magento_intelligence::Index;
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(5);

fn write(root: &Path, path: &str, body: &str) -> PathBuf {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, body).unwrap();
    path
}

fn module(root: &Path, package: &str, name: &str) -> PathBuf {
    write(
        root,
        &format!("{package}/etc/module.xml"),
        &format!("<config><module name=\"{name}\"/></config>"),
    )
}

#[test]
fn incremental_reconciliation_matches_a_clean_rebuild() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = project.path().join("src");
    let alpha = module(&root, "app/code/Case/Alpha", "Case_Alpha");
    let database = state.path().join("incremental.sqlite3");
    let mut index = Index::open(project.path(), &root, &database).unwrap();

    let check = |index: &mut Index, expected: &[(&str, &str)]| {
        assert!(index.refresh(TIMEOUT).unwrap());
        let clean_state = TempDir::new().unwrap();
        let mut clean = Index::open(
            project.path(),
            &root,
            &clean_state.path().join("clean.sqlite3"),
        )
        .unwrap();
        assert!(clean.refresh(TIMEOUT).unwrap());
        let matches = index.query("case_", None).unwrap();
        assert_eq!(matches, clean.query("case_", None).unwrap());
        assert_eq!(
            matches
                .iter()
                .map(|record| (record.name.as_str(), record.path.as_str()))
                .collect::<Vec<_>>(),
            expected
        );
    };
    check(&mut index, &[("Case_Alpha", "src/app/code/Case/Alpha")]);

    let beta = module(&root, "vendor/case/module-beta", "Case_Beta");
    check(
        &mut index,
        &[
            ("Case_Alpha", "src/app/code/Case/Alpha"),
            ("Case_Beta", "src/vendor/case/module-beta"),
        ],
    );

    fs::write(&alpha, "<config><module name='Case_Changed'/></config>").unwrap();
    assert!(!index.refresh(Duration::ZERO).unwrap());
    assert_eq!(index.query("Case_Alpha", None).unwrap().len(), 1);
    check(
        &mut index,
        &[
            ("Case_Beta", "src/vendor/case/module-beta"),
            ("Case_Changed", "src/app/code/Case/Alpha"),
        ],
    );

    fs::rename(
        root.join("app/code/Case/Alpha"),
        root.join("app/code/Case/Renamed"),
    )
    .unwrap();
    check(
        &mut index,
        &[
            ("Case_Beta", "src/vendor/case/module-beta"),
            ("Case_Changed", "src/app/code/Case/Renamed"),
        ],
    );

    fs::remove_file(beta).unwrap();
    check(&mut index, &[("Case_Changed", "src/app/code/Case/Renamed")]);

    // Mutate while the watcher is stopped. Reopening must reconcile persisted facts.
    drop(index);
    module(&root, "app/code/Case/Renamed", "Case_Restarted");
    let mut reopened = Index::open(project.path(), &root, &database).unwrap();
    check(
        &mut reopened,
        &[("Case_Restarted", "src/app/code/Case/Renamed")],
    );
}

#[cfg(unix)]
#[test]
fn scope_and_xml_provenance_survive_vendor_overrides_and_symlinks() {
    use std::os::unix::fs::symlink;

    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let root = project.path().join("src");
    write(
        &root,
        "composer.json",
        r#"{"config":{"vendor-dir":"components"}}"#,
    );
    module(&root, "vendor/case/old", "Case_DefaultVendor");
    module(&root, "generated/code/Case/Generated", "Case_Generated");
    module(outside.path(), "outside", "Case_Outside");
    module(project.path(), "packages/local", "Case_Duplicate");
    module(&root, "components/case/dist", "Case_Duplicate");
    module(&root, "components/case/distinct", "Case_Distribution");
    let xml = "<config>\r\n<!-- 🌱 -->\r\n<module name='Case_&#68;uplicate'><sequence><module name='Case_Sequence'/></sequence></module>\r\n</config>";
    write(&root, "app/code/Case/Editable/etc/module.xml", xml);
    fs::create_dir(root.join("app/code/Case/Editable/view")).unwrap();
    symlink(
        project.path().join("packages/local"),
        root.join("components/case/local"),
    )
    .unwrap();
    symlink(
        outside.path().join("outside"),
        root.join("components/case/outside"),
    )
    .unwrap();
    symlink("cycle", root.join("components/case/cycle")).unwrap();
    symlink(
        root.join("generated/code/Case/Generated"),
        root.join("components/case/generated"),
    )
    .unwrap();

    let database = state.path().join("scope.sqlite3");
    let mut index = Index::open(project.path(), &root, &database).unwrap();
    assert!(index.refresh(TIMEOUT).unwrap());
    let matches = index.query("case_", None).unwrap();
    assert_eq!(
        matches
            .iter()
            .map(|record| record.name.as_str())
            .collect::<Vec<_>>(),
        [
            "Case_Distribution",
            "Case_Duplicate",
            "Case_Duplicate",
            "Case_Duplicate"
        ]
    );
    let copies = index.query("Case_Duplicate", None).unwrap();
    assert_eq!(
        copies
            .iter()
            .map(|record| (record.path.as_str(), record.preferred, record.editable))
            .collect::<Vec<_>>(),
        [
            ("src/app/code/Case/Editable", true, true),
            ("src/components/case/dist", false, false),
            ("src/components/case/local", false, false),
        ]
    );
    assert_eq!(
        copies[0].view.as_deref(),
        Some("src/app/code/Case/Editable/view")
    );
    let vendor_only = index
        .query("Case_Duplicate", Some("src/components/case/dist"))
        .unwrap();
    assert_eq!(vendor_only.len(), 1);
    assert!(!vendor_only[0].preferred);

    let reader = rusqlite::Connection::open(database).unwrap();
    let (start, end): (usize, usize) = reader
        .query_row(
            "SELECT start_byte, end_byte FROM module WHERE source=?1",
            ["src/app/code/Case/Editable/etc/module.xml"],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        &xml[start..end],
        "<module name='Case_&#68;uplicate'><sequence><module name='Case_Sequence'/></sequence></module>"
    );
}

#[test]
fn database_refuses_a_competing_writer_and_another_root() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let first = project.path().join("first");
    let second = project.path().join("second");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    let database = state.path().join("data.sqlite3");

    let index = Index::open(project.path(), &first, &database).unwrap();
    let error = Index::open(project.path(), &first, &database)
        .err()
        .unwrap();
    assert!(error.to_string().contains("busy"));
    drop(index);
    let error = Index::open(project.path(), &second, &database)
        .err()
        .unwrap();
    assert!(error.to_string().contains("another Magento root"));
    assert!(Index::open(project.path(), &first, &database).is_ok());
}

#[test]
fn wal_readers_keep_their_snapshot_while_reconciliation_commits() {
    let project = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let root = project.path().join("src");
    let file = module(&root, "app/code/Case/Alpha", "Case_Before");
    let database = state.path().join("wal.sqlite3");
    let mut index = Index::open(project.path(), &root, &database).unwrap();
    assert!(index.refresh(TIMEOUT).unwrap());

    let mut reader = rusqlite::Connection::open(database).unwrap();
    let snapshot = reader.transaction().unwrap();
    let read = |connection: &rusqlite::Connection| {
        connection
            .query_row("SELECT name FROM module", [], |row| row.get::<_, String>(0))
            .unwrap()
    };
    assert_eq!(read(&snapshot), "Case_Before");

    fs::write(file, "<config><module name='Case_After'/></config>").unwrap();
    assert!(index.refresh(TIMEOUT).unwrap());
    assert_eq!(index.query("Case_After", None).unwrap().len(), 1);
    assert_eq!(read(&snapshot), "Case_Before");
    snapshot.commit().unwrap();
    assert_eq!(read(&reader), "Case_After");
}
