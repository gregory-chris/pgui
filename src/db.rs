use crate::profiles::Profile;
use crate::results::{Column, Snapshot};
use crate::sql::completion::{Catalog, Relation};
use libpq::result::ErrorField;
use libpq::{Connection, Format, PQResult, Status};
use std::collections::HashMap;
use std::fmt;
use std::time::Instant;

// libpq traces connection parameters and SQL, so trace must be compiled out.
const _: () = assert!(!matches!(log::STATIC_MAX_LEVEL, log::LevelFilter::Trace));

#[cfg(test)]
#[path = "db/tests.rs"]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Transaction {
    Idle,
    Active,
    Failed,
    Disconnected,
}

#[derive(Debug)]
pub struct DbError {
    pub message: String,
    pub code: Option<String>,
    pub position: Option<usize>,
    pub outcome_unknown: bool,
    pub detail: Option<String>,
    pub hint: Option<String>,
}

impl DbError {
    pub(crate) fn local(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            position: None,
            outcome_unknown: false,
            detail: None,
            hint: None,
        }
    }

    fn lost() -> Self {
        Self {
            outcome_unknown: true,
            ..Self::local("Connection lost · Outcome unknown")
        }
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DbError {}

/// A session is owned by its worker. A dropped connection is never reset or replayed here.
pub struct Session {
    connection: Option<Connection>,
}

impl Session {
    pub fn connect(profile: &Profile) -> Result<Self, String> {
        let mut profile = profile.clone();
        profile.validate_connection()?;
        let port = profile.port.to_string();
        let mut params = HashMap::from([
            ("host", profile.host.as_str()),
            ("port", port.as_str()),
            ("dbname", profile.database.as_str()),
            ("connect_timeout", "5"),
            ("client_encoding", "UTF8"),
            ("application_name", "PGUI"),
        ]);
        if let Some(user) = profile.username.as_deref() {
            params.insert("user", user);
        }
        if let Some(password) = profile.password.as_deref() {
            params.insert("password", password);
        }

        let connection = Connection::with_params(&params, false).map_err(|error| {
            let message = redact(error.to_string().trim(), profile.password.as_deref());
            format!("Could not connect to PostgreSQL. Check the connection settings: {message}")
        })?;
        if connection.client_encoding() != libpq::Encoding::UTF8 {
            return Err("The connection did not negotiate UTF-8 client encoding.".into());
        }
        Ok(Self {
            connection: Some(connection),
        })
    }

    pub fn status(&self) -> Transaction {
        use libpq::transaction::Status as Native;
        match self.connection.as_ref() {
            Some(connection) if connection.status() == libpq::connection::Status::Ok => {
                match connection.transaction_status() {
                    Native::Idle => Transaction::Idle,
                    Native::Active | Native::InTrans => Transaction::Active,
                    Native::InError => Transaction::Failed,
                    Native::Unknow => Transaction::Disconnected,
                }
            }
            _ => Transaction::Disconnected,
        }
    }

    pub fn standard_strings(&self) -> bool {
        self.connection
            .as_ref()
            .filter(|_| self.status() != Transaction::Disconnected)
            .and_then(|connection| {
                connection
                    .parameter_status("standard_conforming_strings")
                    .ok()
            })
            .is_none_or(|value| value != "off")
    }

    pub fn run(&mut self, sql: &str) -> Result<Snapshot, DbError> {
        if self.status() == Transaction::Disconnected {
            return Err(DbError::local("Not connected. Run again to reconnect."));
        }
        if sql.contains('\0') {
            return Err(DbError::local("SQL cannot contain a NUL character."));
        }
        if is_streaming_copy(sql, self.standard_strings()) {
            return Err(DbError::local(
                "Streaming COPY (STDIN or STDOUT) is not supported. Use an ordinary query or a dedicated COPY client.",
            ));
        }
        self.dispatch(sql)
    }

    fn dispatch(&mut self, sql: &str) -> Result<Snapshot, DbError> {
        let Some(connection) = &self.connection else {
            return Err(DbError::local("Not connected. Run again to reconnect."));
        };
        let result = connection.exec_params(sql, &[], &[], &[], Format::Text);
        let status = result.status();

        if matches!(status, Status::CopyIn | Status::CopyOut | Status::CopyBoth) {
            self.connection = None;
            return Err(DbError {
                outcome_unknown: true,
                ..DbError::local(
                    "Unexpected streaming COPY response. Connection closed · Outcome unknown",
                )
            });
        }
        if !matches!(
            status,
            Status::CommandOk | Status::TuplesOk | Status::EmptyQuery
        ) && (self.status() == Transaction::Disconnected
            || status == Status::BadResponse
            || diagnostic(&result, ErrorField::Sqlstate).is_none())
        {
            self.connection = None;
            return Err(DbError::lost());
        }
        if self.status() != Transaction::Disconnected
            && connection.client_encoding() != libpq::Encoding::UTF8
        {
            self.connection = None;
            return Err(DbError::local(
                "The command changed client encoding. The connection was closed because PGUI requires UTF-8.",
            ));
        }
        match status {
            Status::CommandOk | Status::TuplesOk => snapshot(&result),
            Status::EmptyQuery => Err(DbError::local("There is no SQL command to run.")),
            _ => {
                let password = connection.pass().ok().flatten();
                let message = |field| {
                    diagnostic(&result, field).map(|value| redact(&value, password.as_deref()))
                };
                Err(DbError {
                    message: message(ErrorField::MessagePrimary)
                        .unwrap_or_else(|| "PostgreSQL could not complete the command.".into()),
                    code: diagnostic(&result, ErrorField::Sqlstate),
                    position: diagnostic(&result, ErrorField::StatementPosition)
                        .and_then(|value| value.parse::<usize>().ok())
                        .filter(|&position| position > 0),
                    outcome_unknown: false,
                    detail: message(ErrorField::MessageDetail),
                    hint: message(ErrorField::MessageHint),
                })
            }
        }
    }

    pub fn catalog(&mut self) -> Result<Catalog, String> {
        if self.status() != Transaction::Idle {
            return Err("Catalog refresh requires an idle PostgreSQL connection.".into());
        }
        let snapshot = self.run(CATALOG_SQL).map_err(|error| error.message)?;
        let mut search_path = Vec::new();
        let mut relations: Vec<Relation> = Vec::new();
        for row in snapshot.rows {
            match <[_; 4]>::try_from(row) {
                Ok([Some(_), Some(schema), None, None]) => search_path.push(schema),
                Ok([None, Some(schema), Some(name), column]) => {
                    if let Some(relation) = relations
                        .last_mut()
                        .filter(|relation| relation.schema == schema && relation.name == name)
                    {
                        relation.columns.extend(column);
                    } else {
                        relations.push(Relation {
                            schema,
                            name,
                            columns: column.into_iter().collect(),
                        });
                    }
                }
                _ => return Err("PostgreSQL returned unexpected catalog data.".into()),
            }
        }
        Ok(Catalog {
            search_path,
            relations,
        })
    }
}

pub fn test(profile: &Profile) -> Result<String, String> {
    let start = Instant::now();
    let mut session = Session::connect(profile)?;
    let identity = session
        .run("SELECT pg_catalog.current_database(), current_user")
        .map_err(|error| error.message)?;
    if let Some([Some(database), Some(user)]) = identity.rows.first().map(Vec::as_slice) {
        Ok(format!(
            "Connected to {database} as {user} · {} ms",
            start.elapsed().as_millis()
        ))
    } else {
        Err("PostgreSQL did not return the database and username.".into())
    }
}

fn snapshot(result: &PQResult) -> Result<Snapshot, DbError> {
    let bad_metadata = || DbError::local("PostgreSQL returned invalid result metadata.");
    let fields = result.nfields();
    let columns = (0..fields)
        .map(|column| {
            Ok(Column {
                name: result
                    .field_name(column)
                    .map_err(|_| bad_metadata())?
                    .ok_or_else(bad_metadata)?,
                oid: result.field_type(column),
            })
        })
        .collect::<Result<_, DbError>>()?;
    let rows = (0..result.ntuples())
        .map(|row| {
            (0..fields)
                .map(|column| {
                    result
                        .value(row, column)
                        .map(|value| {
                            std::str::from_utf8(value).map(str::to_owned).map_err(|_| {
                                DbError::local(
                                    "PostgreSQL returned a value that is not valid UTF-8.",
                                )
                            })
                        })
                        .transpose()
                })
                .collect::<Result<_, _>>()
        })
        .collect::<Result<_, _>>()?;
    let tag = result
        .cmd_status()
        .map_err(|_| bad_metadata())?
        .unwrap_or_default();
    // The wrapper parses PQcmdTuples and reports an empty count as a parse error.
    let affected = result.cmd_tuples().ok().map(|count| count as u64);
    Ok(Snapshot {
        columns,
        rows,
        tag,
        affected,
    })
}

fn diagnostic(result: &PQResult, field: ErrorField) -> Option<String> {
    result.error_field(field).ok().flatten().map(str::to_owned)
}

fn redact(text: &str, password: Option<&str>) -> String {
    match password.filter(|value| !value.is_empty()) {
        Some(password) => text.replace(password, "[redacted]"),
        None => text.to_owned(),
    }
}

fn is_streaming_copy(sql: &str, standard_strings: bool) -> bool {
    use pg_query::{NodeEnum, ParserOptions};
    if !sql
        .as_bytes()
        .windows(4)
        .any(|word| word.eq_ignore_ascii_case(b"copy"))
    {
        return false;
    }
    let options = if standard_strings {
        ParserOptions::DEFAULT
    } else {
        ParserOptions::DISABLE_STANDARD_CONFORMING_STRINGS
    };
    let Ok(parsed) = pg_query::parse(sql, options) else {
        return false;
    };
    match parsed.protobuf.stmts.as_slice() {
        [statement] => matches!(
            statement.stmt.as_ref().and_then(|node| node.node.as_ref()),
            Some(NodeEnum::CopyStmt(copy)) if !copy.is_program && copy.filename.is_empty()
        ),
        _ => false,
    }
}

const CATALOG_SQL: &str = "
    SELECT position, schema, relation, column_name
    FROM (
        SELECT path.position, path.schema::pg_catalog.text AS schema,
               NULL::pg_catalog.text AS relation, NULL::pg_catalog.text AS column_name,
               NULL::pg_catalog.int2 AS attribute
        FROM pg_catalog.unnest(pg_catalog.current_schemas(true))
             WITH ORDINALITY AS path(schema, position)
        UNION ALL
        SELECT NULL, n.nspname::pg_catalog.text, c.relname::pg_catalog.text,
               a.attname::pg_catalog.text, a.attnum
        FROM pg_catalog.pg_class AS c
        JOIN pg_catalog.pg_namespace AS n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace
        LEFT JOIN pg_catalog.pg_attribute AS a
            ON a.attrelid OPERATOR(pg_catalog.=) c.oid
            AND a.attnum OPERATOR(pg_catalog.>) 0
            AND NOT a.attisdropped
            AND pg_catalog.has_column_privilege(c.oid, a.attnum, 'SELECT, INSERT, UPDATE, REFERENCES')
        WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
            AND pg_catalog.has_schema_privilege(n.oid, 'USAGE')
            AND NOT pg_catalog.pg_is_other_temp_schema(n.oid)
            AND (
                pg_catalog.has_table_privilege(c.oid, 'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')
                OR a.attnum IS NOT NULL
            )
    ) AS catalog
    ORDER BY position NULLS LAST, schema, relation, attribute
";
