use crate::profiles::Profile;
use crate::results::{Column, Snapshot};
use crate::sql::completion::{Catalog, Relation};
use libpq::result::ErrorField;
use libpq::{Connection, Format, PQResult, Status};
use mio::{Events, Interest, Poll, Token, unix::SourceFd};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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

#[derive(Default)]
pub struct RunControl(AtomicBool);

impl RunControl {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn stopped(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Interruption {
    Stopped,
    TimedOut,
}

impl Interruption {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stopped => "Query stopped",
            Self::TimedOut => "Query timed out",
        }
    }
}

#[derive(Debug)]
pub struct DbError {
    pub message: String,
    pub code: Option<String>,
    pub position: Option<usize>,
    pub outcome_unknown: bool,
    pub detail: Option<String>,
    pub hint: Option<String>,
    pub interruption: Option<Interruption>,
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
            interruption: None,
        }
    }

    fn lost() -> Self {
        Self {
            outcome_unknown: true,
            ..Self::local("Connection lost · Outcome unknown")
        }
    }

    pub fn not_sent() -> Self {
        Self {
            interruption: Some(Interruption::Stopped),
            ..Self::local("Stopped before the command was sent.")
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
        self.run_controlled(sql, &RunControl::default(), Duration::from_secs(30))
    }

    pub fn run_controlled(
        &mut self,
        sql: &str,
        control: &RunControl,
        timeout: Duration,
    ) -> Result<Snapshot, DbError> {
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
        self.dispatch_controlled(sql, control, timeout)
    }

    #[cfg(test)]
    fn dispatch(&mut self, sql: &str) -> Result<Snapshot, DbError> {
        self.dispatch_controlled(sql, &RunControl::default(), Duration::from_secs(30))
    }

    fn dispatch_controlled(
        &mut self,
        sql: &str,
        control: &RunControl,
        timeout: Duration,
    ) -> Result<Snapshot, DbError> {
        if control.stopped() {
            return Err(DbError::not_sent());
        }
        let Some(connection) = &self.connection else {
            return Err(DbError::local("Not connected. Run again to reconnect."));
        };
        let mut io = SocketWait::new()
            .map_err(|_| DbError::local("Could not initialize PostgreSQL socket polling."))?;
        connection
            .set_non_blocking(true)
            .map_err(|_| DbError::local("Could not configure nonblocking PostgreSQL I/O."))?;
        if control.stopped() {
            return Err(DbError::not_sent());
        }
        let start = Instant::now();
        let dispatch = connection.send_query_params(sql, &[], &[], &[], Format::Text);
        if dispatch.is_err() || connection.set_single_row_mode().is_err() {
            self.connection = None;
            return Err(DbError::lost());
        }
        let mut flushed = false;
        let mut terminal = None;
        let mut snapshot = SnapshotBuilder::default();
        let mut interruption = None;
        let mut cancel = None;
        let mut cancel_started = false;
        let mut cancel_done = false;
        loop {
            if !flushed {
                // The wrapper maps both would-block and errors to Err.
                flushed = connection.flush().is_ok();
            }
            if connection.consume_input().is_err() {
                self.connection = None;
                return Err(DbError::lost());
            }

            let mut drained = false;
            while !connection.is_busy() {
                let Some(result) = connection.result() else {
                    drained = true;
                    break;
                };
                match result.status() {
                    Status::SingleTuple => snapshot.push(&result),
                    Status::CopyIn | Status::CopyOut | Status::CopyBoth => {
                        self.connection = None;
                        return Err(DbError {
                            outcome_unknown: true,
                            ..DbError::local(
                                "Unexpected streaming COPY response. Connection closed · Outcome unknown",
                            )
                        });
                    }
                    _ => terminal = Some(result),
                }
                if interruption.is_none() && (control.stopped() || start.elapsed() >= timeout) {
                    break;
                }
            }

            if drained && cancel.is_none() {
                break;
            }
            if interruption.is_none() {
                let reason = if control.stopped() {
                    Some(Interruption::Stopped)
                } else if start.elapsed() >= timeout {
                    Some(Interruption::TimedOut)
                } else {
                    None
                };
                if let Some(reason) = reason {
                    if !flushed {
                        self.connection = None;
                        return Err(DbError {
                            interruption: Some(reason),
                            ..DbError::lost()
                        });
                    }
                    interruption = Some((reason, Instant::now()));
                    if terminal.is_none() {
                        cancel = libpq::Cancel::create(connection)
                            .ok()
                            .and_then(|mut request| {
                                // Inspect the connection because libpq 6.0.1 inverts PQcancelStart's result.
                                let _ = request.start();
                                (request.status() != libpq::connection::Status::Bad
                                    && request.socket().is_ok())
                                .then_some((request, libpq::poll::Status::Writing))
                            });
                        cancel_started = cancel.is_some();
                    }
                }
            }
            if let Some((request, state)) = &mut cancel {
                let interest = if *state == libpq::poll::Status::Reading {
                    Interest::READABLE
                } else {
                    Interest::WRITABLE
                };
                if *state == libpq::poll::Status::Active
                    || request
                        .socket()
                        .is_ok_and(|fd| io.wait(fd, interest, Duration::ZERO).unwrap_or(false))
                {
                    *state = request.pool();
                    cancel_done = *state == libpq::poll::Status::Ok;
                    if matches!(
                        *state,
                        libpq::poll::Status::Ok | libpq::poll::Status::Failed
                    ) {
                        cancel = None;
                    }
                }
            }
            if let Some((reason, requested)) = interruption
                && requested.elapsed() >= Duration::from_secs(3)
            {
                if !drained || terminal.is_none() {
                    self.connection = None;
                    return Err(DbError {
                        interruption: Some(reason),
                        ..DbError::lost()
                    });
                }
                break;
            }
            if !drained {
                let interest = if flushed {
                    Interest::READABLE
                } else {
                    Interest::READABLE | Interest::WRITABLE
                };
                if !connection
                    .socket()
                    .is_ok_and(|fd| io.wait(fd, interest, Duration::from_millis(20)).is_ok())
                {
                    self.connection = None;
                    return Err(DbError::lost());
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        let Some(result) = terminal else {
            self.connection = None;
            return Err(DbError::lost());
        };
        let status = result.status();
        let code = diagnostic(&result, ErrorField::Sqlstate);
        let reason = interruption.map(|(reason, _)| reason);
        if !matches!(
            status,
            Status::CommandOk | Status::TuplesOk | Status::EmptyQuery
        ) && (self.status() == Transaction::Disconnected
            || status == Status::BadResponse
            || code.is_none())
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
        let cancelled = code.as_deref() == Some("57014") && cancel_started;
        // A late cancellation must never target another command on this backend.
        let retire = cancel_started && (!cancelled || !cancel_done);
        let outcome = match status {
            Status::CommandOk | Status::TuplesOk => snapshot.finish(&result),
            Status::EmptyQuery => Err(DbError::local("There is no SQL command to run.")),
            _ => {
                let password = connection.pass().ok().flatten();
                let message = |field| {
                    diagnostic(&result, field).map(|value| redact(&value, password.as_deref()))
                };
                Err(DbError {
                    message: message(ErrorField::MessagePrimary)
                        .unwrap_or_else(|| "PostgreSQL could not complete the command.".into()),
                    code,
                    position: diagnostic(&result, ErrorField::StatementPosition)
                        .and_then(|value| value.parse::<usize>().ok())
                        .filter(|&position| position > 0),
                    outcome_unknown: false,
                    detail: message(ErrorField::MessageDetail),
                    hint: message(ErrorField::MessageHint),
                    interruption: if cancelled { reason } else { None },
                })
            }
        };
        if retire {
            self.connection = None;
        }
        outcome
    }

    pub fn catalog(&mut self) -> Result<Catalog, String> {
        if self.status() != Transaction::Idle {
            return Err("Catalog refresh requires an idle PostgreSQL connection.".into());
        }
        let snapshot = self
            .run_controlled(CATALOG_SQL, &RunControl::default(), Duration::from_secs(10))
            .map_err(|error| error.message)?;
        if snapshot.too_large {
            return Err("The catalog exceeded the memory budget.".into());
        }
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

struct SocketWait {
    poll: Poll,
    events: Events,
}

impl SocketWait {
    fn new() -> io::Result<Self> {
        Ok(Self {
            poll: Poll::new()?,
            events: Events::with_capacity(2),
        })
    }

    fn wait(&mut self, fd: i32, interest: Interest, timeout: Duration) -> io::Result<bool> {
        let mut source = SourceFd(&fd);
        self.poll
            .registry()
            .register(&mut source, Token(0), interest)?;
        let result = self.poll.poll(&mut self.events, Some(timeout));
        self.poll.registry().deregister(&mut source)?;
        match result {
            Ok(()) => Ok(!self.events.is_empty()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(false),
            Err(error) => Err(error),
        }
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

const SNAPSHOT_BUDGET: usize = 64 * 1024 * 1024;

struct SnapshotBuilder {
    columns: Vec<Column>,
    rows: Vec<Vec<Option<String>>>,
    remaining: usize,
    too_large: bool,
    error: Option<DbError>,
}

impl Default for SnapshotBuilder {
    fn default() -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
            remaining: SNAPSHOT_BUDGET,
            too_large: false,
            error: None,
        }
    }
}

impl SnapshotBuilder {
    fn reserve(&mut self, bytes: usize) -> bool {
        if let Some(remaining) = self.remaining.checked_sub(bytes) {
            self.remaining = remaining;
            true
        } else {
            self.too_large = true;
            self.columns = Vec::new();
            self.rows = Vec::new();
            false
        }
    }

    fn read_columns(&mut self, result: &PQResult) -> Result<(), DbError> {
        let fields = result.nfields();
        if self.too_large || !self.columns.is_empty() || fields == 0 {
            return Ok(());
        }
        if !self.reserve(fields.saturating_mul(size_of::<Column>())) {
            return Ok(());
        }
        self.columns = Vec::with_capacity(fields);
        for column in 0..fields {
            let name = result
                .field_name(column)
                .map_err(|_| bad_metadata())?
                .ok_or_else(bad_metadata)?;
            if !self.reserve(name.len()) {
                return Ok(());
            }
            self.columns.push(Column {
                name,
                oid: result.field_type(column),
            });
        }
        Ok(())
    }

    fn push(&mut self, result: &PQResult) {
        if !self.too_large && self.error.is_none() {
            self.error = self.push_row(result).err();
        }
    }

    fn push_row(&mut self, result: &PQResult) -> Result<(), DbError> {
        self.read_columns(result)?;
        if self.too_large {
            return Ok(());
        }
        let fields = result.nfields();
        // Allow for spare capacity from the outer row vector's geometric growth.
        let overhead = (size_of::<Vec<Option<String>>>() * 4)
            .saturating_add(fields.saturating_mul(size_of::<Option<String>>()));
        let bytes = (0..fields).fold(overhead, |bytes, column| {
            bytes.saturating_add(result.value(0, column).map_or(0, <[u8]>::len))
        });
        if self.reserve(bytes) {
            let row = (0..fields)
                .map(|column| {
                    result
                        .value(0, column)
                        .map(std::str::from_utf8)
                        .transpose()
                        .map(|value| value.map(str::to_owned))
                        .map_err(|_| {
                            DbError::local("PostgreSQL returned a value that is not valid UTF-8.")
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            self.rows.push(row);
        }
        Ok(())
    }

    fn finish(mut self, result: &PQResult) -> Result<Snapshot, DbError> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        self.read_columns(result)?;
        let tag = result
            .cmd_status()
            .map_err(|_| bad_metadata())?
            .unwrap_or_default();
        Ok(Snapshot {
            columns: self.columns,
            rows: self.rows,
            tag,
            affected: result.cmd_tuples().ok().map(|count| count as u64),
            too_large: self.too_large,
        })
    }
}

fn bad_metadata() -> DbError {
    DbError::local("PostgreSQL returned invalid result metadata.")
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
