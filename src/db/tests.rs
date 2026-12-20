use super::{Interruption, RunControl, Session, Transaction, is_streaming_copy, test};
use crate::profiles::Profile;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

// Run with PGUI_TEST_POSTGRES_BIN pointing to a native installation's bin directory.
// Each ignored test starts its own disposable UTF-8 cluster and stops it on drop.
struct Fixture {
    directory: TempDir,
    bin: PathBuf,
    port: u16,
}

impl Fixture {
    fn new() -> Self {
        let bin = PathBuf::from(
            std::env::var_os("PGUI_TEST_POSTGRES_BIN")
                .expect("Set PGUI_TEST_POSTGRES_BIN to a PostgreSQL bin directory"),
        );
        let directory = tempfile::Builder::new()
            .prefix("pgui-")
            .tempdir_in("/tmp")
            .expect("create disposable PostgreSQL directory");
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("select a test port");
        let port = listener.local_addr().expect("get test port").port();
        let data = directory.path().join("data");
        let mut init = Command::new(bin.join("initdb"));
        init.args([
            "--no-sync",
            "--locale=C",
            "--encoding=UTF8",
            "--auth-local=trust",
            "--auth-host=scram-sha-256",
        ])
        .arg("--pgdata")
        .arg(&data);
        if let Some(user) = std::env::var_os("PGUSER").filter(|user| !user.is_empty()) {
            init.arg("--username").arg(user);
        }
        successful(&mut init);
        let fixture = Self {
            directory,
            bin,
            port,
        };
        drop(listener);
        let options = format!(
            "-h 127.0.0.1 -k {} -p {port} -c fsync=off",
            fixture.directory.path().display()
        );
        successful(fixture.control().args(["-w", "start", "-o", &options]));
        fixture
    }

    fn control(&self) -> Command {
        let mut command = Command::new(self.bin.join("pg_ctl"));
        command
            .arg("-D")
            .arg(self.directory.path().join("data"))
            .arg("-l")
            .arg(self.directory.path().join("server.log"))
            .args(["-t", "15"]);
        command
    }

    fn socket_profile(&self) -> Profile {
        Profile {
            id: "pgui-fixture".into(),
            name: "Disposable fixture".into(),
            host: self.directory.path().to_string_lossy().into(),
            port: self.port,
            database: "postgres".into(),
            username: None,
            password: None,
        }
    }

    fn socket_session(&self) -> Session {
        let mut session =
            Session::connect(&self.socket_profile()).expect("connect to disposable socket");
        let data = self.directory.path().join("data");
        let real_data = data
            .canonicalize()
            .expect("resolve disposable data directory");
        let actual = session
            .run("SHOW data_directory")
            .expect("identify disposable cluster");
        let actual = actual.rows[0][0].as_deref().expect("get data directory");
        assert!(Path::new(actual) == data || Path::new(actual) == real_data);
        session
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.control().args(["-w", "stop", "-m", "fast"]).output();
    }
}

fn successful(command: &mut Command) {
    let result = command.output().expect("launch PostgreSQL test tool");
    assert!(
        result.status.success(),
        "PostgreSQL test tool failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn recognizes_only_streaming_copy() {
    assert!(is_streaming_copy(
        "/* leading /* nested */ */; CoPY x FROM STDIN;",
        true,
    ));
    assert!(is_streaming_copy(
        "COPY (SELECT '🦀') TO STDOUT WITH (FORMAT CSV)",
        true,
    ));
    assert!(is_streaming_copy(r"COPY (SELECT 'a\'b') TO STDOUT", false));
    assert!(!is_streaming_copy("SELECT 'COPY x FROM STDIN'", true));
    assert!(!is_streaming_copy("COPY x TO '/tmp/pgui.csv'", true));
    assert!(!is_streaming_copy("COPY x TO PROGRAM 'cat'", true));
    assert!(!is_streaming_copy("COPY x TO STDOUT; SELECT 1", true));
}

#[test]
#[ignore = "requires a native disposable PostgreSQL installation"]
fn socket_tcp_and_temporary_connection_test() {
    let fixture = Fixture::new();
    let mut socket = fixture.socket_session();
    assert_eq!(
        socket.run("SELECT inet_client_addr()").unwrap().rows,
        vec![vec![None]]
    );
    socket
        .run(r"CREATE ROLE pgui_tcp LOGIN PASSWORD ' synth'';back\slash '")
        .unwrap();
    socket.run("CREATE SCHEMA pgui_outside").unwrap();
    socket
        .run("CREATE TABLE pgui_outside.fixture (visible int, restricted int)")
        .unwrap();
    socket
        .run("GRANT USAGE ON SCHEMA pgui_outside TO pgui_tcp")
        .unwrap();
    socket
        .run("GRANT SELECT (visible) ON pgui_outside.fixture TO pgui_tcp")
        .unwrap();
    socket.run("BEGIN").unwrap();
    assert!(
        test(&fixture.socket_profile())
            .unwrap()
            .contains("postgres")
    );
    assert_eq!(socket.status(), Transaction::Active);

    let tcp = Profile {
        host: "127.0.0.1".into(),
        username: Some("pgui_tcp".into()),
        password: Some(r" synth';back\slash ".into()),
        ..fixture.socket_profile()
    };
    let mut tcp_session = Session::connect(&tcp).unwrap();
    assert_eq!(
        tcp_session
            .run("SELECT host(inet_client_addr()), current_user")
            .unwrap()
            .rows,
        vec![vec![Some("127.0.0.1".into()), Some("pgui_tcp".into())]]
    );
    let catalog = tcp_session.catalog().unwrap();
    let relation = catalog
        .relations
        .iter()
        .find(|relation| relation.schema == "pgui_outside" && relation.name == "fixture")
        .unwrap();
    assert_eq!(relation.columns, ["visible"]);
    let bad = Profile {
        password: Some("wrong-synthetic-password".into()),
        ..tcp
    };
    let error = test(&bad).unwrap_err();
    assert!(error.contains("authentication"));
    assert!(!error.contains("wrong-synthetic-password"));
    assert_eq!(socket.status(), Transaction::Active);
}

#[test]
#[ignore = "requires a native disposable PostgreSQL installation"]
fn snapshots_preserve_metadata_and_nullable_text() {
    let fixture = Fixture::new();
    let mut session = fixture.socket_session();
    let ddl = session.run("CREATE TEMP TABLE fixture (id int)").unwrap();
    assert_eq!(ddl.tag, "CREATE TABLE");
    assert_eq!(ddl.affected, None);

    let inserted = session
        .run(
            "WITH v(id) AS (VALUES (7)) INSERT INTO fixture SELECT id FROM v RETURNING id AS \"δ\"",
        )
        .unwrap();
    assert_eq!(inserted.tag, "INSERT 0 1");
    assert_eq!(inserted.affected, Some(1));
    assert_eq!(inserted.columns[0].name, "δ");
    assert_eq!(inserted.columns[0].oid, 23);
    assert_eq!(inserted.rows, vec![vec![Some("7".into())]]);
    assert_eq!(
        session.run("SELECT count(*) FROM fixture").unwrap().rows,
        vec![vec![Some("1".into())]]
    );

    let empty = session
        .run("UPDATE fixture SET id = 8 WHERE false RETURNING id")
        .unwrap();
    assert_eq!(empty.tag, "UPDATE 0");
    assert_eq!(empty.affected, Some(0));
    assert_eq!(empty.columns[0].name, "id");
    assert!(empty.rows.is_empty());
    let duplicate = session
        .run("SELECT NULL::text AS x, ''::text AS x, '🦀'::text AS x")
        .unwrap();
    assert_eq!(
        duplicate
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>(),
        ["x", "x", "x"]
    );
    assert_eq!(
        duplicate.rows,
        vec![vec![None, Some("".into()), Some("🦀".into())]]
    );
    assert!(session.run("DELETE FROM fixture; SELECT 1").is_err());
    assert!(session.run("DELETE FROM fixture\0").is_err());
    assert!(session.run("COPY fixture TO STDOUT").is_err());
    assert_eq!(
        session.run("SELECT count(*) FROM fixture").unwrap().rows,
        vec![vec![Some("1".into())]]
    );

    session.run("BEGIN").unwrap();
    assert!(session.run("COPY fixture FROM STDIN").is_err());
    assert_eq!(session.status(), Transaction::Active);
    // Bypass parser preflight to exercise libpq's unexpected streaming status.
    let error = session.dispatch("COPY fixture TO STDOUT").unwrap_err();
    assert!(error.outcome_unknown);
    assert_eq!(session.status(), Transaction::Disconnected);
}

#[test]
#[ignore = "requires a native disposable PostgreSQL installation"]
fn worker_runs_only_the_selected_write_and_exports_the_captured_result() {
    use crate::{
        app::{Run, Worker},
        results::Format,
        sql,
    };
    use std::{ops::Range, sync::Arc};

    let fixture = Fixture::new();
    let worker = Worker::spawn(fixture.socket_profile()).unwrap();
    let execute = |text: &str, source: Range<usize>| {
        let source = sql::selection(text, source, true).unwrap();
        worker
            .run(
                Run {
                    document: Arc::from(text),
                    source,
                    revision: 1,
                    standard_strings: true,
                },
                Arc::default(),
                std::time::Duration::from_secs(30),
            )
            .unwrap()
            .recv_blocking()
            .unwrap()
            .result
            .unwrap()
    };

    let create = "CREATE TEMP TABLE fixture (id int)";
    execute(create, 0..create.len());
    let prefix = "INSERT INTO fixture VALUES (99);\n";
    let write = " INSERT INTO fixture VALUES (7) RETURNING id; ";
    let document = format!("{prefix}{write}DELETE FROM fixture");
    let result = execute(&document, prefix.len()..prefix.len() + write.len());
    assert_eq!(result.rows, vec![vec![Some("7".into())]]);

    let files = tempfile::tempdir().unwrap();
    let csv = files.path().join("result.csv");
    let json = files.path().join("result.json");
    let rendered = result.json().unwrap();
    result.export(&csv, Format::Csv).unwrap();
    result.export(&json, Format::Json).unwrap();
    assert_eq!(std::fs::read_to_string(json).unwrap(), rendered);
    let query = "SELECT id FROM fixture";
    assert_eq!(execute(query, 0..query.len()).rows, result.rows);
}

#[test]
#[ignore = "requires a native disposable PostgreSQL installation"]
fn session_state_errors_catalog_and_disconnect() {
    let fixture = Fixture::new();
    let mut session = fixture.socket_session();
    assert_eq!(session.status(), Transaction::Idle);
    assert!(session.standard_strings());
    session
        .run("SET standard_conforming_strings TO off")
        .unwrap();
    assert!(!session.standard_strings());
    session.run("RESET standard_conforming_strings").unwrap();
    assert!(session.standard_strings());
    session.run("BEGIN").unwrap();
    assert_eq!(session.status(), Transaction::Active);
    assert!(session.catalog().is_err());
    let sql = "SELECT '🌟', missing_fixture_column";
    let error = session.run(sql).unwrap_err();
    assert_eq!(error.code.as_deref(), Some("42703"));
    assert_eq!(error.position, Some("SELECT '🌟', ".chars().count() + 1));
    assert!(!error.outcome_unknown);
    assert_eq!(session.status(), Transaction::Failed);
    assert!(session.catalog().is_err());
    assert_eq!(session.run("COMMIT").unwrap().tag, "ROLLBACK");
    assert_eq!(session.status(), Transaction::Idle);
    let error = session
        .run("DO $$ BEGIN RAISE EXCEPTION 'fixture' USING DETAIL = 'detail', HINT = 'hint'; END $$")
        .unwrap_err();
    assert_eq!(error.detail.as_deref(), Some("detail"));
    assert_eq!(error.hint.as_deref(), Some("hint"));

    session.run("CREATE SCHEMA pgui_outside").unwrap();
    session
        .run("CREATE VIEW pgui_outside.fixture_view AS SELECT 'x' AS \"δ\"")
        .unwrap();
    session.run("BEGIN").unwrap();
    session
        .run("CREATE TEMP TABLE fixture_temp (id text, second int)")
        .unwrap();
    session.run("SET search_path = public, pg_catalog").unwrap();
    assert!(session.catalog().is_err());
    session.run("COMMIT").unwrap();
    let catalog = session.catalog().unwrap();
    assert!(
        !catalog
            .search_path
            .iter()
            .any(|name| name == "pgui_outside")
    );
    assert!(catalog.relations.iter().any(|relation| {
        relation.schema == "pgui_outside"
            && relation.name == "fixture_view"
            && relation.columns == ["δ"]
    }));
    let temp_schema = catalog.search_path.first().unwrap();
    assert!(temp_schema.starts_with("pg_temp_"));
    assert!(catalog.relations.iter().any(|relation| {
        &relation.schema == temp_schema
            && relation.name == "fixture_temp"
            && relation.columns == ["id", "second"]
    }));
    assert!(
        !fixture
            .socket_session()
            .catalog()
            .unwrap()
            .relations
            .iter()
            .any(|relation| { relation.name == "fixture_temp" })
    );

    let error = session
        .run("SELECT pg_terminate_backend(pg_backend_pid())")
        .unwrap_err();
    assert!(error.outcome_unknown);
    assert_eq!(session.status(), Transaction::Disconnected);
    assert!(!session.run("SELECT 1").unwrap_err().outcome_unknown);
    let unavailable = Profile {
        host: Path::new(&fixture.socket_profile().host)
            .join("nonexistent")
            .to_string_lossy()
            .into(),
        ..fixture.socket_profile()
    };
    assert!(Session::connect(&unavailable).is_err());

    let mut session = fixture.socket_session();
    let changed = session.run("SET client_encoding TO LATIN1").unwrap_err();
    assert!(!changed.outcome_unknown);
    assert_eq!(session.status(), Transaction::Disconnected);
}

#[test]
#[ignore = "requires a native disposable PostgreSQL installation"]
fn timeout_and_manual_stop_preserve_transaction_state_and_do_not_replay() {
    use crate::app::{Run, Worker};

    let fixture = Fixture::new();
    let worker = Worker::spawn(fixture.socket_profile()).unwrap();
    let send = |sql: &str, control, timeout| {
        worker
            .run(
                Run {
                    document: Arc::from(sql),
                    source: 0..sql.len(),
                    revision: 1,
                    standard_strings: true,
                },
                control,
                timeout,
            )
            .unwrap()
    };
    let run = |sql| {
        send(sql, Arc::default(), Duration::from_secs(10))
            .recv_blocking()
            .unwrap()
    };
    run("CREATE TEMP TABLE fixture_stop (id int)")
        .result
        .unwrap();
    let already_stopped = Arc::new(RunControl::default());
    already_stopped.stop();
    let skipped = send(
        "INSERT INTO fixture_stop VALUES (1)",
        already_stopped,
        Duration::from_secs(10),
    )
    .recv_blocking()
    .unwrap();
    assert_eq!(
        skipped.result.unwrap_err().interruption,
        Some(Interruption::Stopped)
    );

    run("BEGIN").result.unwrap();
    let timed_out = send(
        "SELECT pg_sleep(30)",
        Arc::default(),
        Duration::from_millis(150),
    )
    .recv_blocking()
    .unwrap();
    assert_eq!(timed_out.transaction, Transaction::Failed);
    let error = timed_out.result.unwrap_err();
    assert_eq!(error.interruption, Some(Interruption::TimedOut));
    assert_eq!(error.code.as_deref(), Some("57014"));
    assert!(!error.outcome_unknown);
    let recovered = run("ROLLBACK");
    assert_eq!(recovered.transaction, Transaction::Idle);
    assert_eq!(timed_out.session_id, recovered.session_id);

    let control = Arc::new(RunControl::default());
    let stopping = send(
        "SELECT pg_sleep(30) /* stop fixture */",
        control.clone(),
        Duration::from_secs(10),
    );
    let mut observer = fixture.socket_session();
    let start = Instant::now();
    loop {
        let active = observer.run(
            "SELECT count(*) FROM pg_stat_activity
             WHERE pid <> pg_backend_pid() AND state = 'active' AND query LIKE '%/* stop fixture */%'",
        ).unwrap();
        if active.rows == [vec![Some("1".into())]] {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "query did not become active"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    control.stop();
    let stopped = stopping.recv_blocking().unwrap();
    assert_eq!(stopped.transaction, Transaction::Idle);
    assert_eq!(
        stopped.result.unwrap_err().interruption,
        Some(Interruption::Stopped)
    );

    let late = Arc::new(RunControl::default());
    let write = send(
        "INSERT INTO fixture_stop VALUES (2) RETURNING id",
        late.clone(),
        Duration::from_secs(10),
    )
    .recv_blocking()
    .unwrap();
    assert_eq!(write.result.unwrap().affected, Some(1));
    late.stop();
    assert_eq!(
        run("SELECT id FROM fixture_stop").result.unwrap().rows,
        [vec![Some("2".into())]]
    );
    let lost = run("SELECT pg_terminate_backend(pg_backend_pid())");
    assert!(lost.result.unwrap_err().outcome_unknown);
    assert!(lost.session_id.is_none());
    let reconnected = run("SELECT 1");
    assert_ne!(reconnected.session_id, stopped.session_id);
    assert_eq!(reconnected.result.unwrap().rows, [vec![Some("1".into())]]);
}

#[test]
#[ignore = "requires a native disposable PostgreSQL installation"]
fn streamed_results_drain_oversized_writes_and_flush_large_commands() {
    let fixture = Fixture::new();
    let mut session = fixture.socket_session();
    let large_sql = format!("/* {} */ SELECT 7", "x".repeat(12 * 1024 * 1024));
    assert_eq!(
        session.run(&large_sql).unwrap().rows,
        [vec![Some("7".into())]]
    );
    drop(large_sql);

    let oversized = session
        .run("SELECT repeat('x', 1024 * 1024) FROM generate_series(1, 66)")
        .unwrap();
    assert!(oversized.too_large);
    assert!(oversized.rows.is_empty());
    assert!(oversized.json().is_err());

    session
        .run("CREATE TEMP TABLE fixture_large (id int)")
        .unwrap();
    let oversized_write = session.run(
        "INSERT INTO fixture_large SELECT generate_series(1, 66) RETURNING repeat('x', 1024 * 1024)",
    ).unwrap();
    assert!(oversized_write.too_large);
    assert_eq!(oversized_write.tag, "INSERT 0 66");
    assert_eq!(oversized_write.affected, Some(66));
    assert_eq!(session.status(), Transaction::Idle);
    assert_eq!(
        session
            .run("SELECT count(*) FROM fixture_large")
            .unwrap()
            .rows,
        [vec![Some("66".into())]]
    );
}

#[test]
#[ignore = "requires a native disposable PostgreSQL installation"]
fn manual_catalog_refresh_uses_the_live_idle_session() {
    use crate::app::{CatalogRefresh, Run, Worker};
    let fixture = Fixture::new();
    let worker = Worker::spawn(fixture.socket_profile()).unwrap();
    let run = |sql: &str| {
        worker
            .run(
                Run {
                    document: Arc::from(sql),
                    source: 0..sql.len(),
                    revision: 1,
                    standard_strings: true,
                },
                Arc::default(),
                Duration::from_secs(10),
            )
            .unwrap()
            .recv_blocking()
            .unwrap()
    };
    let refresh = || worker.catalog().unwrap().recv_blocking().unwrap();
    let CatalogRefresh::Ready {
        catalog: Ok(_),
        session_id: initial_session,
        ..
    } = refresh()
    else {
        panic!("initial catalog load failed")
    };
    let initial = run("SELECT 1");
    assert_eq!(initial.session_id, Some(initial_session));
    assert_eq!(run("BEGIN").session_id, initial.session_id);
    run("CREATE TEMP TABLE fixture_catalog (only_here int)")
        .result
        .unwrap();
    assert!(matches!(refresh(), CatalogRefresh::Skipped));
    run("COMMIT").result.unwrap();
    let CatalogRefresh::Ready {
        catalog: Ok(catalog),
        ..
    } = refresh()
    else {
        panic!("catalog refresh failed")
    };
    assert!(
        catalog
            .relations
            .iter()
            .any(|r| r.name == "fixture_catalog" && r.columns == ["only_here"])
    );
    let disconnected = run("SELECT pg_terminate_backend(pg_backend_pid())");
    disconnected.result.unwrap_err();
    assert_eq!(disconnected.session_id, None);
    let CatalogRefresh::Ready {
        catalog: Ok(catalog),
        session_id: reconnected_session,
        ..
    } = refresh()
    else {
        panic!("catalog refresh failed")
    };
    assert_ne!(reconnected_session, initial_session);
    assert_eq!(run("SELECT 1").session_id, Some(reconnected_session));
    assert!(
        catalog
            .relations
            .iter()
            .all(|r| r.name != "fixture_catalog")
    );
}
