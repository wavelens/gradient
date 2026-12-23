/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#[cfg(test)]
mod tests {
    use gradient_entity::ids::BuildAttemptId;
    use gradient_types::RuntimeConfig;
    use sea_orm::prelude::Uuid;

    use crate::extract::ExportAccess;
    use crate::logs::FetchedLogs;
    use crate::redact::tests::opts;
    use crate::report_file::ReportFileWriter;
    use crate::schema::ReportOptions;
    use crate::tables::{
        ColumnValueChange, eval_scope_tables, exec_tables, identity_store_path_mapper,
        instance_tables,
    };

    const HASH: &str = "2s7ijz3qblblfb903r4spy3pvd7ag35f";
    const PASSWORD: &str = "hunter2";

    fn example_value(change: ColumnValueChange) -> String {
        match change {
            ColumnValueChange::Plain => "1".into(),
            ColumnValueChange::Identity(kind) => format!("acme-{kind}"),
            ColumnValueChange::Feature => "acme-feature".into(),
            ColumnValueChange::Url => {
                format!("https://bot:{PASSWORD}@cache.acme.example/acme?token={PASSWORD}")
            }
            ColumnValueChange::Repository => {
                format!("https://bot:{PASSWORD}@git.acme.example/acme-org/acme-app.git")
            }
            ColumnValueChange::Package => "acmelib-4.6.9".into(),
            ColumnValueChange::PackageList => "acmelib,acmetool".into(),
            ColumnValueChange::Attribute => "packages.x86_64-linux.acmelib".into(),
            ColumnValueChange::StoreHash => HASH.into(),
            ColumnValueChange::StorePath => format!("/nix/store/{HASH}-acmelib-4.6.9.drv"),
            ColumnValueChange::StorePathList => {
                format!("/nix/store/{HASH}-acmelib-4.6.9 /nix/store/{HASH}-acmetool")
            }
            ColumnValueChange::FreeText => free_text(),
            ColumnValueChange::Json
            | ColumnValueChange::JsonWithInstance
            | ColumnValueChange::JsonForSuperuser => serde_json::json!({
                "kind": "kept",
                "labels": ["acme-label"],
                "image": format!("/nix/store/{HASH}-acmelib-4.6.9"),
                "contention_per_worker": {"acme-worker": 1.5},
            })
            .to_string(),
            ColumnValueChange::UnknownText => "acme-unknown".into(),
        }
    }

    fn free_text() -> String {
        format!(
            "acme-project: fetch git@git.acme.example:acme-org/acme-app.git and \
             https://bot:{PASSWORD}@git.acme.example/acme-org/acme-app for ops@acme.example, \
             acmelib-4.6.9 and acmelate-1.0 of /nix/store/{HASH}-acmelib-4.6.9 failed on acme-worker"
        )
    }

    fn write_report(opts: ReportOptions) -> (tempfile::TempDir, rusqlite::Connection) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("r.db");
        let access = ExportAccess {
            evaluation: Uuid::nil(),
            project: Uuid::nil(),
            superuser: true,
            readable_caches: Vec::new(),
        };
        let mut writer = ReportFileWriter::create(
            &path,
            &access,
            opts,
            RuntimeConfig::from_cli(&gradient_types::Cli::default()).expect("config"),
            identity_store_path_mapper(),
            &[("project".into(), "acme-project".into())],
        )
        .expect("create");
        for spec in eval_scope_tables()
            .iter()
            .chain(exec_tables())
            .chain(instance_tables())
        {
            let row = spec
                .columns
                .iter()
                .map(|(_, change)| Some(example_value(*change)))
                .collect();
            writer.write_table(spec, vec![row]).expect(spec.name);
        }
        let logs = FetchedLogs {
            entries: vec![
                (BuildAttemptId::now_v7(), free_text()),
                (
                    BuildAttemptId::now_v7(),
                    format!("building /nix/store/{HASH}-acmelate-1.0.drv"),
                ),
            ],
            ..FetchedLogs::default()
        };
        writer.write_pending_and_commit(Some(&logs)).expect("write");
        (dir, rusqlite::Connection::open(&path).expect("reopen"))
    }

    fn values_with(conn: &rusqlite::Connection, needle: &str) -> Vec<String> {
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .and_then(|mut s| s.query_map([], |r| r.get(0)).and_then(|m| m.collect()))
            .expect("tables");

        let mut hits = Vec::new();
        for table in tables {
            let mut stmt = conn
                .prepare(&format!("SELECT * FROM \"{table}\""))
                .expect("select");
            let columns: Vec<String> = stmt.column_names().map(str::to_owned).collect();
            let mut rows = stmt.query([]).expect("query");
            while let Some(row) = rows.next().expect("row") {
                for (i, column) in columns.iter().enumerate() {
                    if let Ok(text) = row.get::<_, String>(i)
                        && text.contains(needle)
                    {
                        hits.push(format!("{table}.{column}: {text}"));
                    }
                }
            }
        }
        hits
    }

    #[test]
    fn no_name_of_any_column_stays_in_a_fully_anonymized_report() {
        let (_dir, conn) = write_report(opts(true, true));
        assert_eq!(values_with(&conn, "acme"), Vec::<String>::new());
        assert!(!values_with(&conn, HASH).is_empty(), "store hashes stay");
    }

    #[test]
    fn a_password_in_a_url_is_never_exported() {
        for (identities, packages) in [(false, false), (true, false), (false, true), (true, true)] {
            let (_dir, conn) = write_report(opts(identities, packages));
            assert_eq!(values_with(&conn, PASSWORD), Vec::<String>::new());
        }
    }

    #[test]
    fn each_option_changes_only_its_own_names() {
        let (_dir, conn) = write_report(opts(true, false));
        assert!(!values_with(&conn, "acmelib-4.6.9").is_empty());
        assert_eq!(values_with(&conn, "acme-org"), Vec::<String>::new());

        let (_dir, conn) = write_report(opts(false, true));
        assert_eq!(values_with(&conn, "acmelib"), Vec::<String>::new());
        assert!(!values_with(&conn, "git@git.acme.example:acme-org").is_empty());
    }
}
