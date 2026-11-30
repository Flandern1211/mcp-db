//! Read-only connectivity probe used by the admin profile editor.
//!
//! The tester receives an already-resolved DSN, opens a short-lived connection,
//! and returns non-secret server facts. It never writes and never logs the DSN.

use std::time::Duration;

use async_trait::async_trait;
use mysql_async::prelude::Queryable;
use tokio_postgres::NoTls;

use crate::error::{Error, Result};
use crate::state::Driver;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionInfo {
    pub database: String,
    pub user: String,
    pub server_version: String,
}

#[async_trait]
pub trait ConnectionTester: Send + Sync {
    async fn test(&self, driver: Driver, dsn: &str) -> Result<ConnectionInfo>;
}

pub struct PostgresConnectionTester;

impl PostgresConnectionTester {
    async fn test_dsn(&self, dsn: &str) -> Result<ConnectionInfo> {
        let _config: tokio_postgres::Config = dsn.parse().map_err(|_| {
            Error::InvalidInput("connection string is not a valid PostgreSQL DSN".to_string())
        })?;
        let (client, connection) =
            tokio::time::timeout(CONNECT_TIMEOUT, tokio_postgres::connect(dsn, NoTls))
                .await
                .map_err(|_| Error::ExecutionNotStarted("connection test timed out".to_string()))?
                .map_err(|error| {
                    Error::ExecutionNotStarted(format!(
                        "connection test failed: {}",
                        describe_error(&error)
                    ))
                })?;
        let connection_task = tokio::spawn(async move {
            let _ = connection.await;
        });
        let row = tokio::time::timeout(
            QUERY_TIMEOUT,
            client.query_one(
                "SELECT current_database()::text, current_user::text,
                        current_setting('server_version')",
                &[],
            ),
        )
        .await
        .map_err(|_| Error::ExecutionNotStarted("connection test query timed out".to_string()))?
        .map_err(|error| {
            Error::ExecutionNotStarted(format!(
                "connection test query failed: {}",
                describe_error(&error)
            ))
        })?;
        connection_task.abort();
        Ok(ConnectionInfo {
            database: row.get(0),
            user: row.get(1),
            server_version: row.get(2),
        })
    }
}

#[async_trait]
impl ConnectionTester for PostgresConnectionTester {
    async fn test(&self, driver: Driver, dsn: &str) -> Result<ConnectionInfo> {
        if driver != Driver::Postgres {
            return Err(Error::InvalidInput(
                "PostgreSQL connection tester requires a postgres profile".to_string(),
            ));
        }
        self.test_dsn(dsn).await
    }
}

pub struct MysqlConnectionTester;

impl MysqlConnectionTester {
    async fn test_dsn(&self, dsn: &str) -> Result<ConnectionInfo> {
        let opts = mysql_async::Opts::from_url(dsn).map_err(|_| {
            Error::InvalidInput(
                "connection string is not a valid MySQL URL supported by this build".to_string(),
            )
        })?;
        let mut connection = tokio::time::timeout(CONNECT_TIMEOUT, mysql_async::Conn::new(opts))
            .await
            .map_err(|_| Error::ExecutionNotStarted("connection test timed out".to_string()))?
            .map_err(|error| {
                Error::ExecutionNotStarted(format!(
                    "connection test failed: {}",
                    describe_error(&error)
                ))
            })?;
        let row = tokio::time::timeout(
            QUERY_TIMEOUT,
            connection
                .query_first::<mysql_async::Row, _>("SELECT DATABASE(), CURRENT_USER(), VERSION()"),
        )
        .await
        .map_err(|_| Error::ExecutionNotStarted("connection test query timed out".to_string()))?
        .map_err(|error| {
            Error::ExecutionNotStarted(format!(
                "connection test query failed: {}",
                describe_error(&error)
            ))
        })?;
        let _ = connection.disconnect().await;
        let Some(row) = row else {
            return Err(Error::ExecutionNotStarted(
                "connection test returned no rows".to_string(),
            ));
        };
        Ok(ConnectionInfo {
            database: row
                .get::<Option<String>, _>(0)
                .flatten()
                .unwrap_or_default(),
            user: row.get::<String, _>(1).unwrap_or_default(),
            server_version: row.get::<String, _>(2).unwrap_or_default(),
        })
    }
}

#[async_trait]
impl ConnectionTester for MysqlConnectionTester {
    async fn test(&self, driver: Driver, dsn: &str) -> Result<ConnectionInfo> {
        if driver != Driver::Mysql {
            return Err(Error::InvalidInput(
                "MySQL connection tester requires a mysql profile".to_string(),
            ));
        }
        self.test_dsn(dsn).await
    }
}

/// Dispatches a connection probe to the adapter for the profile's source driver.
pub struct DriverConnectionTester;

#[async_trait]
impl ConnectionTester for DriverConnectionTester {
    async fn test(&self, driver: Driver, dsn: &str) -> Result<ConnectionInfo> {
        match driver {
            Driver::Postgres => PostgresConnectionTester.test_dsn(dsn).await,
            Driver::Mysql => MysqlConnectionTester.test_dsn(dsn).await,
            Driver::Sqlite => Err(Error::InvalidInput(
                "SQLite profiles use a database file path, not a network connection".to_string(),
            )),
        }
    }
}

/// `tokio_postgres::Error`'s Display often only says "error connecting to
/// server"; the DNS/refused/auth cause sits in the source chain.
fn describe_error(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !parts.iter().any(|part| part == &text) {
            parts.push(text);
        }
        source = cause.source();
    }
    parts.join(": ")
}
