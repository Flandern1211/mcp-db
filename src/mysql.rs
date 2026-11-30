use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mysql_async::consts::ColumnType;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, Params, Row, Value as MysqlValue};
use serde_json::{json, Map, Number, Value};
use tokio::sync::OwnedSemaphorePermit;

use crate::credentials::CredentialResolver;
use crate::error::{Error, Result};
use crate::executor::{MutationOutcome, QueryOutcome, SqlExecutor};
use crate::metadata::MetadataProvider;
use crate::postgres::{ProfileConnections, DEFAULT_STATEMENT_TIMEOUT_MS};
use crate::state::{Profile, ProfilePurpose};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_INIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Opens one short-lived MySQL connection per call. Query profile connections are
/// forced into a read-only session and verified natively before any caller
/// statement runs.
struct MysqlConnection {
    resolver: Arc<dyn CredentialResolver>,
    connections: Arc<ProfileConnections>,
}

impl MysqlConnection {
    fn new(resolver: Arc<dyn CredentialResolver>, connections: Arc<ProfileConnections>) -> Self {
        Self {
            resolver,
            connections,
        }
    }

    async fn open(
        &self,
        profile: &Profile,
        read_only: bool,
    ) -> Result<(Conn, OwnedSemaphorePermit)> {
        // Admission happens before credential resolution or any database connection.
        let permit = self.connections.acquire(profile)?;
        let dsn = self.resolver.resolve(&profile.credential_ref)?;
        let opts = Opts::from_url(dsn.trim()).map_err(|_| {
            Error::InvalidInput(
                "MySQL credential must be a mysql:// URL supported by this build".to_string(),
            )
        })?;
        let mut connection = tokio::time::timeout(CONNECT_TIMEOUT, Conn::new(opts))
            .await
            .map_err(|_| Error::ResourceLimit("MySQL connection timed out".to_string()))?
            .map_err(|_| Error::MetadataUnavailable)?;
        if read_only {
            tokio::time::timeout(SESSION_INIT_TIMEOUT, prepare_read_only(&mut connection))
                .await
                .map_err(|_| {
                    Error::ResourceLimit("MySQL session initialization timed out".to_string())
                })??;
        }
        Ok((connection, permit))
    }
}

fn statement_timeout(profile: &Profile) -> Duration {
    Duration::from_millis(
        profile
            .statement_timeout_ms
            .unwrap_or(DEFAULT_STATEMENT_TIMEOUT_MS),
    )
}

/// A query profile must prove its read-only boundary with the database itself:
/// session default plus an explicit read-only transaction, then real DML and DDL
/// attempts that the server must deny.
async fn prepare_read_only(connection: &mut Conn) -> Result<()> {
    connection
        .query_drop("SET SESSION TRANSACTION READ ONLY")
        .await
        .map_err(database_error)?;
    if read_only_flag(connection).await? != 1 {
        return Err(Error::InvalidInput(
            "query profile is not read-only".to_string(),
        ));
    }

    let database: Option<String> = connection
        .query_first::<Option<String>, _>("SELECT DATABASE()")
        .await
        .map_err(database_error)?
        .flatten();
    let Some(database) = database else {
        return Err(Error::InvalidInput(
            "MySQL query profile requires a default database for read-only verification"
                .to_string(),
        ));
    };

    connection
        .query_drop("START TRANSACTION READ ONLY")
        .await
        .map_err(database_error)?;

    let mut failure = None;
    let table: Option<String> = connection
        .exec_first(
            "SELECT c.table_name
               FROM information_schema.columns c
               JOIN information_schema.tables t
                 ON t.table_schema = c.table_schema AND t.table_name = c.table_name
              WHERE c.table_schema = ? AND t.table_type = 'BASE TABLE'
              ORDER BY c.table_name, c.ordinal_position
              LIMIT 1",
            Params::Positional(vec![text_value(&database)]),
        )
        .await
        .map_err(database_error)?;
    if let Some(table) = table {
        let sql = format!("DELETE FROM {} WHERE 0", qualified(&database, &table));
        match connection.query_drop(&sql).await {
            Err(error) if is_read_only_denial(&error) => {}
            Err(error) => {
                failure = Some(Error::InvalidInput(format!(
                    "query profile failed native read-only DML verification: {error}"
                )));
            }
            Ok(()) => {
                failure = Some(Error::InvalidInput(
                    "query profile failed native read-only DML verification: statement succeeded"
                        .to_string(),
                ));
            }
        }
    }

    let probe = format!("mcpdb_readonly_probe_{:016x}", rand::random::<u64>());
    let sql = format!("CREATE TABLE {} (id INT)", qualified(&database, &probe));
    match connection.query_drop(&sql).await {
        Err(error) if is_read_only_denial(&error) => {}
        Err(error) => {
            failure.get_or_insert_with(|| {
                Error::InvalidInput(format!(
                    "query profile failed native read-only DDL verification: {error}"
                ))
            });
        }
        Ok(()) => {
            // The probe succeeded, so the server did not enforce read-only. Drop
            // our own probe if this connection can still do so, then fail closed.
            let _ = connection
                .query_drop(format!(
                    "DROP TABLE IF EXISTS {}",
                    qualified(&database, &probe)
                ))
                .await;
            failure = Some(Error::InvalidInput(
                "query profile failed native read-only DDL verification: statement succeeded"
                    .to_string(),
            ));
        }
    }
    let _ = connection.query_drop("ROLLBACK").await;
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

async fn read_only_flag(connection: &mut Conn) -> Result<i64> {
    match connection
        .query_first::<i64, _>("SELECT @@session.transaction_read_only")
        .await
    {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err(Error::InvalidInput(
            "query profile read-only state is unavailable".to_string(),
        )),
        Err(error) if server_code(&error) == Some(1193) => connection
            .query_first::<i64, _>("SELECT @@session.tx_read_only")
            .await
            .map_err(database_error)?
            .ok_or_else(|| {
                Error::InvalidInput("query profile read-only state is unavailable".to_string())
            }),
        Err(error) => Err(database_error(error)),
    }
}

fn is_read_only_denial(error: &mysql_async::Error) -> bool {
    matches!(
        server_code(error),
        Some(1044 | 1142 | 1143 | 1227 | 1290 | 1792)
    )
}

fn server_code(error: &mysql_async::Error) -> Option<u16> {
    match error {
        mysql_async::Error::Server(server) => Some(server.code),
        _ => None,
    }
}

pub fn database_error(error: mysql_async::Error) -> Error {
    match server_code(&error) {
        Some(1205 | 1969 | 3024) => {
            Error::ResourceLimit("MySQL statement timeout or lock wait".to_string())
        }
        Some(1062) => Error::Conflict("duplicate key violation".to_string()),
        Some(1451 | 1452) => Error::Conflict("foreign key violation".to_string()),
        Some(1792) => Error::InvalidInput("query profile is read-only".to_string()),
        Some(1044 | 1142 | 1143 | 1227) => {
            Error::InvalidInput("database permission denied".to_string())
        }
        _ => Error::MetadataUnavailable,
    }
}

fn text_value(value: &str) -> MysqlValue {
    MysqlValue::Bytes(value.as_bytes().to_vec())
}

fn qualified(database: &str, table: &str) -> String {
    format!("{}.{}", quote_identifier(database), quote_identifier(table))
}

fn quote_identifier(value: &str) -> String {
    format!("`{}`", value.replace('`', "``"))
}

fn json_to_mysql(value: &Value) -> Result<MysqlValue> {
    Ok(match value {
        Value::Null => MysqlValue::NULL,
        Value::Bool(flag) => MysqlValue::Int(i64::from(*flag)),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                MysqlValue::Int(integer)
            } else if let Some(integer) = number.as_u64() {
                MysqlValue::UInt(integer)
            } else {
                MysqlValue::Double(number.as_f64().unwrap_or_default())
            }
        }
        Value::String(text) => text_value(text),
        other => {
            return Err(Error::SqlRejected(format!(
                "parameter type {} is not supported",
                type_name(other)
            )))
        }
    })
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn is_binary(column_type: ColumnType) -> bool {
    matches!(
        column_type,
        ColumnType::MYSQL_TYPE_BIT
            | ColumnType::MYSQL_TYPE_TINY_BLOB
            | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
            | ColumnType::MYSQL_TYPE_LONG_BLOB
            | ColumnType::MYSQL_TYPE_BLOB
            | ColumnType::MYSQL_TYPE_GEOMETRY
    )
}

fn hex_bytes(bytes: &[u8]) -> Value {
    Value::String(format!(
        "0x{}",
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ))
}

fn mysql_value_to_json(value: &MysqlValue, column_type: ColumnType) -> Value {
    match value {
        MysqlValue::NULL => Value::Null,
        MysqlValue::Bytes(bytes) => {
            if is_binary(column_type) {
                hex_bytes(bytes)
            } else {
                Value::String(String::from_utf8_lossy(bytes).into_owned())
            }
        }
        MysqlValue::Int(integer) => Value::Number((*integer).into()),
        MysqlValue::UInt(integer) => Value::Number((*integer).into()),
        MysqlValue::Float(real) => Number::from_f64(f64::from(*real))
            .map(Value::Number)
            .unwrap_or(Value::Null),
        MysqlValue::Double(real) => Number::from_f64(*real)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        MysqlValue::Date(year, month, day, hour, minute, second, micros) => Value::String(
            format_datetime(*year, *month, *day, *hour, *minute, *second, *micros),
        ),
        MysqlValue::Time(negative, days, hours, minutes, seconds, micros) => Value::String(
            format_time(*negative, *days, *hours, *minutes, *seconds, *micros),
        ),
    }
}

fn format_datetime(
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    micros: u32,
) -> String {
    let date = format!("{year:04}-{month:02}-{day:02}");
    if hour == 0 && minute == 0 && second == 0 && micros == 0 {
        return date;
    }
    let time = format!("{hour:02}:{minute:02}:{second:02}");
    if micros == 0 {
        format!("{date} {time}")
    } else {
        format!("{date} {time}.{micros:06}")
    }
}

fn format_time(
    negative: bool,
    days: u32,
    hours: u8,
    minutes: u8,
    seconds: u8,
    micros: u32,
) -> String {
    let sign = if negative { "-" } else { "" };
    let total_hours = days * 24 + u32::from(hours);
    let base = format!("{sign}{total_hours:02}:{minutes:02}:{seconds:02}");
    if micros == 0 {
        base
    } else {
        format!("{base}.{micros:06}")
    }
}

fn row_to_json(row: &Row) -> Value {
    let columns = row.columns();
    let mut object = Map::new();
    for (index, column) in columns.iter().enumerate() {
        let value = row
            .as_ref(index)
            .map(|value| mysql_value_to_json(value, column.column_type()))
            .unwrap_or(Value::Null);
        object.insert(column.name_str().into_owned(), value);
    }
    Value::Object(object)
}

fn row_string(row: &Row, index: usize) -> Result<String> {
    row.get::<String, _>(index)
        .ok_or(Error::MetadataUnavailable)
}

fn row_optional_string(row: &Row, index: usize) -> Result<Option<String>> {
    row.get::<Option<String>, _>(index)
        .ok_or(Error::MetadataUnavailable)
}

pub struct MysqlExecutor {
    connection: MysqlConnection,
}

impl MysqlExecutor {
    pub fn new(resolver: Arc<dyn CredentialResolver>) -> Self {
        Self::with_connections(resolver, Arc::new(ProfileConnections::default()))
    }

    pub fn with_connections(
        resolver: Arc<dyn CredentialResolver>,
        connections: Arc<ProfileConnections>,
    ) -> Self {
        Self {
            connection: MysqlConnection::new(resolver, connections),
        }
    }
}

#[async_trait]
impl SqlExecutor for MysqlExecutor {
    async fn query(
        &self,
        profile: &Profile,
        sql: &str,
        params: &[Value],
        max_rows: usize,
    ) -> Result<QueryOutcome> {
        if profile.purpose != ProfilePurpose::Query {
            return Err(Error::InvalidInput(
                "query tool requires a query profile".to_string(),
            ));
        }
        let params = params
            .iter()
            .map(json_to_mysql)
            .collect::<Result<Vec<_>>>()?;
        let sql = sql.to_string();
        let (mut connection, _permit) = self.connection.open(profile, true).await?;
        let result = tokio::time::timeout(statement_timeout(profile), async {
            connection
                .query_drop("START TRANSACTION READ ONLY")
                .await
                .map_err(database_error)?;
            let mut result = connection
                .exec_iter(&sql, Params::Positional(params))
                .await
                .map_err(database_error)?;
            let mut columns = Vec::new();
            let mut rows = Vec::new();
            let mut row_count = 0_usize;
            while let Some(row) = result.next().await.map_err(database_error)? {
                row_count += 1;
                if rows.len() < max_rows {
                    if columns.is_empty() {
                        columns = row
                            .columns()
                            .iter()
                            .map(|column| column.name_str().into_owned())
                            .collect();
                    }
                    rows.push(row_to_json(&row));
                }
            }
            let _ = result.drop_result().await;
            let _ = connection.query_drop("ROLLBACK").await;
            let returned_rows = row_count.min(max_rows);
            Ok(QueryOutcome {
                columns,
                rows,
                row_count,
                returned_rows,
                truncated: row_count > max_rows,
            })
        })
        .await;
        match result {
            Ok(outcome) => outcome,
            Err(_) => {
                drop(connection);
                Err(Error::ResourceLimit(
                    "MySQL statement timeout or cancellation".to_string(),
                ))
            }
        }
    }

    async fn mutate(
        &self,
        profile: &Profile,
        sql: &str,
        params: &[Value],
    ) -> Result<MutationOutcome> {
        if !matches!(
            profile.purpose,
            ProfilePurpose::Mutate | ProfilePurpose::Schema
        ) {
            return Err(Error::InvalidInput(
                "write tool requires a mutate or schema profile".to_string(),
            ));
        }
        let params = params
            .iter()
            .map(json_to_mysql)
            .collect::<Result<Vec<_>>>()?;
        let sql = sql.to_string();
        let (mut connection, _permit) = self.connection.open(profile, false).await?;
        let result = tokio::time::timeout(statement_timeout(profile), async {
            if params.is_empty() {
                connection.query_drop(&sql).await.map_err(database_error)?;
            } else {
                connection
                    .exec_drop(&sql, Params::Positional(params))
                    .await
                    .map_err(database_error)?;
            }
            Ok(connection.affected_rows())
        })
        .await;
        match result {
            Ok(Ok(row_count)) => Ok(MutationOutcome { row_count }),
            Ok(Err(Error::ResourceLimit(_))) => Err(Error::ExecutionUnknown),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                drop(connection);
                Err(Error::ExecutionUnknown)
            }
        }
    }

    async fn explain(&self, profile: &Profile, explain_sql: &str) -> Result<Value> {
        if profile.purpose != ProfilePurpose::Query {
            return Err(Error::InvalidInput(
                "explain requires a query profile".to_string(),
            ));
        }
        let explain_sql = explain_sql.trim().to_string();
        if !explain_sql
            .to_ascii_uppercase()
            .starts_with("EXPLAIN FORMAT=JSON ")
            || explain_sql.to_ascii_uppercase().contains("ANALYZE")
        {
            return Err(Error::InvalidInput(
                "MySQL explain requires EXPLAIN FORMAT=JSON".to_string(),
            ));
        }
        let (mut connection, _permit) = self.connection.open(profile, true).await?;
        let result = tokio::time::timeout(statement_timeout(profile), async {
            connection
                .query_drop("START TRANSACTION READ ONLY")
                .await
                .map_err(database_error)?;
            let plan: Option<String> = connection
                .query_first(&explain_sql)
                .await
                .map_err(database_error)?;
            let _ = connection.query_drop("ROLLBACK").await;
            match plan {
                Some(plan) => serde_json::from_str(&plan).map_err(|_| Error::MetadataUnavailable),
                None => Ok(Value::Null),
            }
        })
        .await;
        match result {
            Ok(outcome) => outcome,
            Err(_) => {
                drop(connection);
                Err(Error::ResourceLimit(
                    "MySQL statement timeout or cancellation".to_string(),
                ))
            }
        }
    }
}

pub struct MysqlMetadata {
    connection: MysqlConnection,
}

impl MysqlMetadata {
    pub fn new(resolver: Arc<dyn CredentialResolver>) -> Self {
        Self::with_connections(resolver, Arc::new(ProfileConnections::default()))
    }

    pub fn with_connections(
        resolver: Arc<dyn CredentialResolver>,
        connections: Arc<ProfileConnections>,
    ) -> Self {
        Self {
            connection: MysqlConnection::new(resolver, connections),
        }
    }
}

#[async_trait]
impl MetadataProvider for MysqlMetadata {
    async fn list_tables(&self, profile: &Profile, schema: Option<&str>) -> Result<Value> {
        let schema = schema.map(text_value).unwrap_or(MysqlValue::NULL);
        let (mut connection, _permit) = self.connection.open(profile, true).await?;
        let result = tokio::time::timeout(statement_timeout(profile), async {
            connection
                .query_drop("START TRANSACTION READ ONLY")
                .await
                .map_err(database_error)?;
            let rows = connection
                .exec::<Row, _, _>(
                    "SELECT table_schema, table_name, table_type
                       FROM information_schema.tables
                      WHERE table_schema = COALESCE(?, DATABASE())
                        AND table_schema NOT IN
                            ('mysql', 'information_schema', 'performance_schema', 'sys')
                      ORDER BY table_schema, table_name",
                    Params::Positional(vec![schema]),
                )
                .await
                .map_err(database_error)?;
            let _ = connection.query_drop("ROLLBACK").await;
            rows.iter()
                .map(|row| {
                    Ok(json!({
                        "schema": row_string(row, 0)?,
                        "name": row_string(row, 1)?,
                        "kind": row_string(row, 2)?,
                    }))
                })
                .collect::<Result<Vec<_>>>()
        })
        .await;
        match result {
            Ok(tables) => Ok(Value::Array(tables?)),
            Err(_) => {
                drop(connection);
                Err(Error::ResourceLimit(
                    "MySQL statement timeout or cancellation".to_string(),
                ))
            }
        }
    }

    async fn describe_table(
        &self,
        profile: &Profile,
        table: &str,
        schema: Option<&str>,
    ) -> Result<Value> {
        let schema_param = schema.map(text_value).unwrap_or(MysqlValue::NULL);
        let (mut connection, _permit) = self.connection.open(profile, true).await?;
        let result = tokio::time::timeout(statement_timeout(profile), async {
            connection
                .query_drop("START TRANSACTION READ ONLY")
                .await
                .map_err(database_error)?;
            let effective_schema: Option<String> = connection
                .exec_first::<Option<String>, _, _>(
                    "SELECT COALESCE(?, DATABASE())",
                    Params::Positional(vec![schema_param]),
                )
                .await
                .map_err(database_error)?
                .flatten();
            let Some(schema) = effective_schema else {
                let _ = connection.query_drop("ROLLBACK").await;
                return Ok(describe_payload(
                    None,
                    table,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                ));
            };
            let params = || Params::Positional(vec![text_value(&schema), text_value(table)]);

            let columns = connection
                .exec::<Row, _, _>(
                    "SELECT column_name, column_type, is_nullable, column_default
                       FROM information_schema.columns
                      WHERE table_schema = ? AND table_name = ?
                      ORDER BY ordinal_position",
                    params(),
                )
                .await
                .map_err(database_error)?
                .iter()
                .map(|row| {
                    Ok(json!({
                        "name": row_string(row, 0)?,
                        "type": row_string(row, 1)?,
                        "nullable": row_string(row, 2)? == "YES",
                        "default": row_optional_string(row, 3)?,
                    }))
                })
                .collect::<Result<Vec<_>>>()?;

            let primary_key = connection
                .exec::<Row, _, _>(
                    "SELECT column_name
                       FROM information_schema.key_column_usage
                      WHERE table_schema = ? AND table_name = ?
                        AND constraint_name = 'PRIMARY'
                      ORDER BY ordinal_position",
                    params(),
                )
                .await
                .map_err(database_error)?
                .iter()
                .map(|row| row_string(row, 0))
                .collect::<Result<Vec<_>>>()?;

            let indexes = connection
                .exec::<Row, _, _>(
                    "SELECT index_name, non_unique,
                            GROUP_CONCAT(column_name ORDER BY seq_in_index SEPARATOR ',')
                       FROM information_schema.statistics
                      WHERE table_schema = ? AND table_name = ?
                      GROUP BY index_name, non_unique
                      ORDER BY index_name",
                    params(),
                )
                .await
                .map_err(database_error)?
                .iter()
                .map(|row| {
                    let name = row_string(row, 0)?;
                    let non_unique = row.get::<i64, _>(1).unwrap_or(1);
                    let columns = row_optional_string(row, 2)?.unwrap_or_default();
                    let prefix = if non_unique == 0 { "UNIQUE KEY" } else { "KEY" };
                    Ok(json!({
                        "name": name,
                        "definition": format!("{prefix} {name} ({columns})"),
                    }))
                })
                .collect::<Result<Vec<_>>>()?;

            let foreign_keys = connection
                .exec::<Row, _, _>(
                    "SELECT constraint_name, column_name, referenced_table_schema,
                            referenced_table_name, referenced_column_name
                       FROM information_schema.key_column_usage
                      WHERE table_schema = ? AND table_name = ?
                        AND referenced_table_name IS NOT NULL
                      ORDER BY constraint_name, ordinal_position",
                    params(),
                )
                .await
                .map_err(database_error)?
                .iter()
                .map(|row| {
                    Ok(json!({
                        "name": row_string(row, 0)?,
                        "column": row_string(row, 1)?,
                        "references_schema": row_string(row, 2)?,
                        "references_table": row_string(row, 3)?,
                        "references_column": row_string(row, 4)?,
                    }))
                })
                .collect::<Result<Vec<_>>>()?;

            let _ = connection.query_drop("ROLLBACK").await;
            Ok(describe_payload(
                Some(&schema),
                table,
                columns,
                primary_key,
                indexes,
                foreign_keys,
            ))
        })
        .await;
        match result {
            Ok(value) => value,
            Err(_) => {
                drop(connection);
                Err(Error::ResourceLimit(
                    "MySQL statement timeout or cancellation".to_string(),
                ))
            }
        }
    }

    async fn explain(&self, _profile: &Profile, _sql: &str, _params: &[Value]) -> Result<Value> {
        // Explain runs through the executor so the policy layer sees the statement.
        Err(Error::MetadataUnavailable)
    }
}

fn describe_payload(
    schema: Option<&str>,
    table: &str,
    columns: Vec<Value>,
    primary_key: Vec<String>,
    indexes: Vec<Value>,
    foreign_keys: Vec<Value>,
) -> Value {
    json!({
        "schema": schema,
        "table": table,
        "columns": columns,
        "primary_key": primary_key,
        "indexes": indexes,
        "foreign_keys": foreign_keys,
    })
}
