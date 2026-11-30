//! Run only against an explicitly authorized, isolated MySQL 8.x test database:
//! `scripts/mysqltest.sh` provisions one, or set `MCPDB_TEST_MYSQL_DSN` and
//! `MCPDB_TEST_MYSQL_RO_DSN` and run
//! `cargo test --test mysql_driver -- --ignored`.
//!
//! `MCPDB_TEST_MYSQL_DSN` is a read-write account with ALL on the test database.
//! `MCPDB_TEST_MYSQL_RO_DSN` is a SELECT-only account on the same database.
//! `readonly_fixture(id BIGINT PRIMARY KEY, name VARCHAR(64))` must contain at
//! least two rows. Tests reset the fixture through the read-write account and
//! create/drop their own uniquely named tables, so they are order-independent.

use std::sync::Arc;

use mcp_db::mysql::{MysqlExecutor, MysqlMetadata};
use mcp_db::{
    validate_for_driver, ConnectionTester, CredentialResolver, Driver, DriverConnectionTester,
    Error, MetadataProvider, Profile, ProfilePurpose, SqlExecutor,
};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, Row};

/// All tests share `readonly_fixture`; serialize them so one test's reset cannot
/// land between another test's before/after snapshots.
static FIXTURE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct DsnResolver(String);

impl CredentialResolver for DsnResolver {
    fn resolve(&self, _reference: &str) -> Result<String, Error> {
        Ok(self.0.clone())
    }
}

fn rw_dsn() -> String {
    std::env::var("MCPDB_TEST_MYSQL_DSN")
        .ok()
        .filter(|dsn| !dsn.trim().is_empty())
        .expect("set MCPDB_TEST_MYSQL_DSN to an authorized read-write test account")
}

fn ro_dsn() -> String {
    std::env::var("MCPDB_TEST_MYSQL_RO_DSN")
        .ok()
        .filter(|dsn| !dsn.trim().is_empty())
        .expect("set MCPDB_TEST_MYSQL_RO_DSN to an authorized read-only test account")
}

fn profile(purpose: ProfilePurpose, statement_timeout_ms: Option<u64>) -> Profile {
    Profile {
        id: 1,
        source_id: "mysql-test".to_string(),
        name: "test".to_string(),
        purpose,
        credential_ref: "keyring:test/mysql".to_string(),
        enabled: true,
        version: 1,
        max_connections: Some(4),
        statement_timeout_ms,
    }
}

async fn connect(dsn: &str) -> Conn {
    let opts = Opts::from_url(dsn).expect("MySQL test DSN must be a valid mysql:// URL");
    Conn::new(opts)
        .await
        .expect("explicit MySQL test connection failed")
}

fn unique_name(prefix: &str) -> String {
    format!("{prefix}_{:016x}", rand::random::<u64>())
}

async fn reset_fixture(connection: &mut Conn) {
    connection
        .query_drop("DELETE FROM readonly_fixture")
        .await
        .expect("fixture reset DELETE failed");
    connection
        .query_drop("INSERT INTO readonly_fixture (id, name) VALUES (1, 'one'), (2, 'two')")
        .await
        .expect("fixture reset INSERT failed");
}

async fn fixture_rows(connection: &mut Conn) -> Vec<(i64, String)> {
    connection
        .query::<Row, _>("SELECT id, name FROM readonly_fixture ORDER BY id")
        .await
        .expect("fixture SELECT failed")
        .iter()
        .map(|row| {
            (
                row.get::<i64, _>(0).expect("fixture id must be bigint"),
                row.get::<String, _>(1)
                    .expect("fixture name must be varchar"),
            )
        })
        .collect()
}

fn server_code(error: &mysql_async::Error) -> Option<u16> {
    match error {
        mysql_async::Error::Server(server) => Some(server.code),
        _ => None,
    }
}

async fn assert_account_denies(connection: &mut Conn, sql: &str) {
    let error = match connection.query_drop(sql).await {
        Ok(()) => panic!("account unexpectedly allowed: {sql}"),
        Err(error) => error,
    };
    assert!(
        matches!(
            server_code(&error),
            Some(1044 | 1142 | 1143 | 1227 | 1290 | 1792)
        ),
        "expected a privilege or read-only denial for {sql}, got {error}"
    );
}

async fn assert_query_profile_denies(executor: &MysqlExecutor, profile: &Profile, sql: &str) {
    match executor.query(profile, sql, &[], 100).await {
        Err(Error::InvalidInput(_)) => {}
        Err(other) => panic!("expected a read-only denial for {sql}, got {other:?}"),
        Ok(_) => panic!("query profile unexpectedly allowed: {sql}"),
    }
}

#[tokio::test]
#[ignore = "requires explicit MCPDB_TEST_MYSQL_DSN and an isolated MySQL fixture"]
async fn query_profile_denies_dml_and_ddl_without_changing_fixture() {
    let _fixture = FIXTURE_LOCK.lock().await;
    let mut admin = connect(&rw_dsn()).await;
    reset_fixture(&mut admin).await;
    let probe = unique_name("readonly_probe");
    let extra = unique_name("readonly_extra");
    admin
        .query_drop(format!("CREATE TABLE {probe} (id INT)"))
        .await
        .expect("probe table setup failed");

    let resolver = Arc::new(DsnResolver(rw_dsn()));
    let executor = MysqlExecutor::new(resolver);
    let query_profile = profile(ProfilePurpose::Query, Some(5_000));

    let outcome = executor
        .query(
            &query_profile,
            "SELECT id, name FROM readonly_fixture ORDER BY id",
            &[],
            100,
        )
        .await
        .expect("query profile SELECT failed");
    assert_eq!(outcome.row_count, 2, "fixture rows must be readable");
    let before = fixture_rows(&mut admin).await;

    for sql in [
        "INSERT INTO readonly_fixture (id, name) VALUES (99, 'inserted')".to_string(),
        "UPDATE readonly_fixture SET name = 'updated' WHERE id = 1".to_string(),
        "DELETE FROM readonly_fixture WHERE id = 1".to_string(),
        format!("DROP TABLE {probe}"),
        format!("ALTER TABLE {probe} ADD COLUMN extra INT"),
        format!("CREATE TABLE {extra} (id INT)"),
    ] {
        assert_query_profile_denies(&executor, &query_profile, &sql).await;
        assert_eq!(
            fixture_rows(&mut admin).await,
            before,
            "fixture rows changed after {sql}"
        );
        let probe_columns: i64 = admin
            .query_first(format!(
                "SELECT COUNT(*) FROM information_schema.columns
                  WHERE table_schema = DATABASE() AND table_name = '{probe}'"
            ))
            .await
            .expect("probe schema query failed")
            .expect("probe schema count");
        assert_eq!(probe_columns, 1, "probe schema changed after {sql}");
    }

    let outcome = executor
        .query(
            &query_profile,
            "SELECT COUNT(*) AS total FROM readonly_fixture",
            &[],
            100,
        )
        .await
        .expect("query profile SELECT after denials failed");
    assert_eq!(
        outcome.row_count, 1,
        "query profile must recover after denials"
    );

    admin
        .query_drop(format!("DROP TABLE IF EXISTS {probe}"))
        .await
        .expect("probe cleanup failed");
    admin
        .query_drop(format!("DROP TABLE IF EXISTS {extra}"))
        .await
        .expect("extra cleanup failed");
    reset_fixture(&mut admin).await;
}

#[tokio::test]
#[ignore = "requires explicit MCPDB_TEST_MYSQL_RO_DSN and an isolated MySQL fixture"]
async fn read_only_account_denies_writes_without_changing_fixture() {
    let _fixture = FIXTURE_LOCK.lock().await;
    let mut admin = connect(&rw_dsn()).await;
    reset_fixture(&mut admin).await;
    let probe = unique_name("account_probe");
    let extra = unique_name("account_extra");
    admin
        .query_drop(format!("CREATE TABLE {probe} (id INT)"))
        .await
        .expect("probe table setup failed");

    let mut read_only = connect(&ro_dsn()).await;
    let before = fixture_rows(&mut read_only).await;
    assert!(before.len() >= 2, "fixture must contain at least two rows");

    for sql in [
        "INSERT INTO readonly_fixture (id, name) VALUES (99, 'inserted')".to_string(),
        "UPDATE readonly_fixture SET name = 'updated' WHERE id = 1".to_string(),
        "DELETE FROM readonly_fixture WHERE id = 1".to_string(),
        format!("DROP TABLE {probe}"),
        format!("ALTER TABLE {probe} ADD COLUMN extra INT"),
        format!("CREATE TABLE {extra} (id INT)"),
    ] {
        assert_account_denies(&mut read_only, &sql).await;
        assert_eq!(
            fixture_rows(&mut read_only).await,
            before,
            "fixture rows changed after {sql}"
        );
    }

    admin
        .query_drop(format!("DROP TABLE IF EXISTS {probe}"))
        .await
        .expect("probe cleanup failed");
    admin
        .query_drop(format!("DROP TABLE IF EXISTS {extra}"))
        .await
        .expect("extra cleanup failed");
    reset_fixture(&mut admin).await;
}

#[tokio::test]
#[ignore = "requires explicit MCPDB_TEST_MYSQL_DSN and an isolated MySQL fixture"]
async fn mutate_profile_writes_and_metadata_matches() {
    let _fixture = FIXTURE_LOCK.lock().await;
    let mut admin = connect(&rw_dsn()).await;
    reset_fixture(&mut admin).await;
    let parent = unique_name("meta_parent");
    let child = unique_name("meta_child");
    let constraint = unique_name("fk_child_parent");
    admin
        .query_drop(format!(
            "CREATE TABLE {parent} (id BIGINT PRIMARY KEY, name VARCHAR(64) NOT NULL)"
        ))
        .await
        .expect("parent table setup failed");
    admin
        .query_drop(format!(
            "CREATE TABLE {child} (
               id BIGINT PRIMARY KEY,
               parent_id BIGINT NOT NULL,
               note VARCHAR(64),
               KEY {child}_parent_idx (parent_id),
               CONSTRAINT {constraint} FOREIGN KEY (parent_id) REFERENCES {parent} (id)
             )"
        ))
        .await
        .expect("child table setup failed");
    admin
        .query_drop(format!(
            "INSERT INTO {parent} (id, name) VALUES (1, 'one'), (2, 'two'), (3, 'three')"
        ))
        .await
        .expect("parent rows setup failed");

    let resolver = Arc::new(DsnResolver(rw_dsn()));
    let executor = MysqlExecutor::new(resolver.clone());
    let metadata = MysqlMetadata::new(resolver);
    let query_profile = profile(ProfilePurpose::Query, Some(5_000));
    let mutate_profile = profile(ProfilePurpose::Mutate, Some(5_000));

    let inserted = executor
        .mutate(
            &mutate_profile,
            &format!("INSERT INTO {child} (id, parent_id, note) VALUES (?, ?, ?)"),
            &[
                serde_json::json!(1),
                serde_json::json!(1),
                serde_json::json!("created"),
            ],
        )
        .await
        .expect("mutate INSERT failed");
    assert_eq!(inserted.row_count, 1);
    let updated = executor
        .mutate(
            &mutate_profile,
            &format!("UPDATE {child} SET note = ? WHERE id = ?"),
            &[serde_json::json!("updated"), serde_json::json!(1)],
        )
        .await
        .expect("mutate UPDATE failed");
    assert_eq!(updated.row_count, 1);
    let deleted = executor
        .mutate(
            &mutate_profile,
            &format!("DELETE FROM {child} WHERE id = ?"),
            &[serde_json::json!(1)],
        )
        .await
        .expect("mutate DELETE failed");
    assert_eq!(deleted.row_count, 1);

    let tables = metadata
        .list_tables(&query_profile, None)
        .await
        .expect("list_tables failed");
    let tables = tables.as_array().expect("list_tables must return an array");
    for name in [&parent, &child] {
        assert!(
            tables
                .iter()
                .any(|table| table["name"].as_str() == Some(name.as_str())
                    && table["kind"].as_str() == Some("BASE TABLE")
                    && table["schema"].as_str().is_some()),
            "list_tables must include {name}"
        );
    }

    let description = metadata
        .describe_table(&query_profile, &child, None)
        .await
        .expect("describe_table failed");
    assert_eq!(description["table"].as_str(), Some(child.as_str()));
    assert_eq!(description["primary_key"], serde_json::json!(["id"]));
    let columns = description["columns"]
        .as_array()
        .expect("columns must be an array");
    assert_eq!(columns.len(), 3);
    assert!(
        columns
            .iter()
            .any(|column| column["name"].as_str() == Some("note")
                && column["type"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("varchar"))),
        "describe_table must report column types"
    );
    assert!(
        description["indexes"]
            .as_array()
            .expect("indexes must be an array")
            .iter()
            .any(|index| index["definition"]
                .as_str()
                .is_some_and(|definition| definition.contains(child.as_str()))),
        "describe_table must report the child index"
    );
    assert!(
        description["foreign_keys"]
            .as_array()
            .expect("foreign_keys must be an array")
            .iter()
            .any(|foreign_key| foreign_key["references_table"].as_str() == Some(parent.as_str())),
        "describe_table must report the foreign key"
    );

    let validated = validate_for_driver(
        &format!("SELECT id, name FROM {parent} ORDER BY id"),
        Driver::Mysql,
    )
    .expect("explain input must validate");
    let plan = executor
        .explain(&query_profile, &validated.explain_sql())
        .await
        .expect("explain failed");
    assert!(
        plan.get("query_block").is_some(),
        "MySQL JSON explain must contain query_block"
    );

    let truncated = executor
        .query(
            &query_profile,
            &format!("SELECT id FROM {parent} ORDER BY id"),
            &[],
            2,
        )
        .await
        .expect("max_rows query failed");
    assert_eq!(truncated.row_count, 3);
    assert_eq!(truncated.returned_rows, 2);
    assert!(truncated.truncated);

    let info = DriverConnectionTester
        .test(Driver::Mysql, &rw_dsn())
        .await
        .expect("MySQL connection test failed");
    assert_eq!(info.database, "mcpdb_test");
    assert!(info.user.contains("mcpdb_rw"));
    assert!(!info.server_version.is_empty());

    admin
        .query_drop(format!("DROP TABLE IF EXISTS {child}"))
        .await
        .expect("child cleanup failed");
    admin
        .query_drop(format!("DROP TABLE IF EXISTS {parent}"))
        .await
        .expect("parent cleanup failed");
    reset_fixture(&mut admin).await;
}

#[tokio::test]
#[ignore = "requires explicit MCPDB_TEST_MYSQL_DSN and an isolated MySQL fixture"]
async fn query_profile_times_out_and_recovers() {
    let _fixture = FIXTURE_LOCK.lock().await;
    let mut admin = connect(&rw_dsn()).await;
    reset_fixture(&mut admin).await;

    let resolver = Arc::new(DsnResolver(rw_dsn()));
    let executor = MysqlExecutor::new(resolver);
    let query_profile = profile(ProfilePurpose::Query, Some(100));

    match executor
        .query(&query_profile, "SELECT SLEEP(2)", &[], 10)
        .await
    {
        Err(Error::ResourceLimit(_)) => {}
        other => panic!("expected a statement timeout, got {other:?}"),
    }

    let outcome = executor
        .query(
            &query_profile,
            "SELECT COUNT(*) AS total FROM readonly_fixture",
            &[],
            10,
        )
        .await
        .expect("query after timeout failed");
    assert_eq!(outcome.row_count, 1);
    reset_fixture(&mut admin).await;
}
