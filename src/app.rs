use crate::{
    db::{DbError, Session, Transaction},
    profiles::Profile,
    results::Snapshot,
    sql::completion::Catalog,
};
use std::{
    ops::Range,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

pub struct Run {
    pub document: Arc<str>,
    pub source: Range<usize>,
    pub revision: u64,
    pub standard_strings: bool,
}

pub struct Outcome {
    pub run: Run,
    pub result: Result<Snapshot, DbError>,
    pub transaction: Transaction,
    pub standard_strings: bool,
    pub elapsed: Duration,
}

enum Request {
    Run(Run, smol::channel::Sender<Outcome>),
    Catalog(smol::channel::Sender<CatalogRefresh>),
}

pub enum CatalogRefresh {
    Skipped,
    Loaded(Catalog),
    Disconnected,
}

pub struct Worker(mpsc::Sender<Request>);

impl Worker {
    pub fn spawn(profile: Profile) -> Result<Self, String> {
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("postgres-session".into())
            .spawn(move || {
                let mut session = None;
                let mut next = None;
                while let Some(request) = next.take().or_else(|| receiver.recv().ok()) {
                    match request {
                        Request::Run(run, response) => {
                            let outcome = execute(&profile, &mut session, run);
                            let _ = response.try_send(outcome);
                        }
                        Request::Catalog(response) => {
                            if let Ok(request) = receiver.try_recv() {
                                next = Some(request);
                                let _ = response.try_send(CatalogRefresh::Skipped);
                                continue;
                            }
                            let catalog = session
                                .as_mut()
                                .filter(|session| session.status() == Transaction::Idle)
                                .and_then(|session| session.catalog().ok());
                            let event = if session.as_ref().is_some_and(|session| {
                                session.status() == Transaction::Disconnected
                            }) {
                                CatalogRefresh::Disconnected
                            } else if let Some(catalog) = catalog {
                                CatalogRefresh::Loaded(catalog)
                            } else {
                                CatalogRefresh::Skipped
                            };
                            let _ = response.try_send(event);
                        }
                    }
                }
            })
            .map_err(|error| format!("Could not start the database worker: {error}"))?;
        Ok(Self(sender))
    }

    pub fn run(&self, run: Run) -> Result<smol::channel::Receiver<Outcome>, String> {
        self.request(|response| Request::Run(run, response))
    }

    pub fn catalog(&self) -> Result<smol::channel::Receiver<CatalogRefresh>, String> {
        self.request(Request::Catalog)
    }

    fn request<T>(
        &self,
        request: impl FnOnce(smol::channel::Sender<T>) -> Request,
    ) -> Result<smol::channel::Receiver<T>, String> {
        let (sender, receiver) = smol::channel::bounded(1);
        self.0
            .send(request(sender))
            .map_err(|_| "The database worker stopped. Select the connection again.".to_string())?;
        Ok(receiver)
    }
}

fn execute(profile: &Profile, session: &mut Option<Session>, run: Run) -> Outcome {
    let start = Instant::now();
    let mut standard_strings = run.standard_strings;
    let result = (|| {
        if session
            .as_ref()
            .is_none_or(|session| session.status() == Transaction::Disconnected)
        {
            *session = Some(Session::connect(profile).map_err(DbError::local)?);
        }
        let session = session
            .as_mut()
            .ok_or_else(|| DbError::local("The database connection is unavailable."))?;
        standard_strings = session.standard_strings();
        if standard_strings != run.standard_strings {
            return Err(DbError::local(
                "The server’s string syntax differs from the editor’s previous setting. Review the updated highlight and run again.",
            ));
        }
        let sql = run
            .document
            .get(run.source.clone())
            .ok_or_else(|| DbError::local("The SQL range is no longer valid."))?;
        let result = session.run(sql);
        if session.status() != Transaction::Disconnected {
            standard_strings = session.standard_strings();
        }
        result
    })();
    let transaction = session
        .as_ref()
        .map_or(Transaction::Disconnected, Session::status);
    if transaction == Transaction::Disconnected {
        *session = None;
    }
    Outcome {
        run,
        result,
        transaction,
        standard_strings,
        elapsed: start.elapsed(),
    }
}

pub fn source_position(run: &Run, position: usize) -> Option<(usize, usize, Range<usize>)> {
    let sql = run.document.get(run.source.clone())?;
    let character = position.checked_sub(1)?;
    let in_sql = sql.char_indices().nth(character).map(|(byte, _)| byte);
    let byte = run.source.start
        + in_sql.or_else(|| (character == sql.chars().count()).then_some(sql.len()))?;
    let before = run.document.get(..byte)?;
    let line = before.bytes().filter(|&byte| byte == b'\n').count() + 1;
    let column = before.rsplit('\n').next()?.chars().count() + 1;
    let end = byte
        + run
            .document
            .get(byte..)?
            .chars()
            .next()
            .map_or(0, char::len_utf8);
    Some((line, column, byte..end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_positions_are_unicode_characters_in_the_captured_source() {
        let document: Arc<str> = "SELECT 0;\r\n  SELECT 'é', missing".into();
        let start = "SELECT 0;\r\n  ".len();
        let run = Run {
            source: start..document.len(),
            document,
            revision: 1,
            standard_strings: true,
        };
        let (line, column, range) = source_position(&run, 13).unwrap();
        assert_eq!((line, column), (2, 15));
        assert_eq!(&run.document[range], "m");
        assert!(source_position(&run, 0).is_none());
    }
}
