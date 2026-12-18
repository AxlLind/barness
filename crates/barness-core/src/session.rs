use std::fs::{self, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};

use crate::model::{Message, ToolCall};

const SCHEMA: &str = include_str!("schema.sql");
const SCHEMA_VERSION: i64 = 1;
const MAX_RECENT_PROMPTS: i64 = 200;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("cannot open the session database: {0}")]
    Io(#[from] io::Error),
    #[error("session database: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("cannot encode or decode a stored message: {0}")]
    Message(#[from] serde_json::Error),
    #[error("the project path is not valid UTF-8")]
    ProjectPath,
    #[error("the session database has schema version {0}, which this barness does not support")]
    UnsupportedSchema(i64),
    #[error("session {0} was continued by another barness; start a new session or continue again")]
    ContinuedElsewhere(i64),
}

#[derive(Debug)]
pub struct Session {
    database: Connection,
    id: i64,
    messages: Vec<Message>,
}

impl Session {
    pub fn create(database: &Path, project: &Path) -> Result<Self, SessionError> {
        let database = open(database)?;
        database.execute(
            "INSERT INTO sessions (project, created_at) VALUES (?1, ?2)",
            params![text(project)?, now_ms()],
        )?;
        Ok(Self {
            id: database.last_insert_rowid(),
            database,
            messages: Vec::new(),
        })
    }

    pub fn resume_latest(database: &Path, project: &Path) -> Result<Option<Self>, SessionError> {
        let database = open(database)?;
        let latest = database
            .query_row(
                "SELECT sessions.id
                 FROM sessions JOIN messages ON messages.session_id = sessions.id
                 WHERE sessions.project = ?1
                 GROUP BY sessions.id
                 ORDER BY max(messages.created_at) DESC, sessions.id DESC
                 LIMIT 1",
                [text(project)?],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = latest else {
            return Ok(None);
        };
        let messages = database
            .prepare("SELECT message FROM messages WHERE session_id = ?1 ORDER BY position")?
            .query_map([id], |row| row.get::<_, String>(0))?
            .map(|message| Ok(serde_json::from_str(&message?)?))
            .collect::<Result<_, SessionError>>()?;
        Ok(Some(Self {
            database,
            id,
            messages,
        }))
    }

    pub fn append(&mut self, message: Message) -> Result<(), SessionError> {
        let inserted = self.database.execute(
            "INSERT INTO messages (session_id, position, created_at, message)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                self.id,
                self.messages.len() as i64,
                now_ms(),
                serde_json::to_string(&message)?
            ],
        );
        match inserted {
            Ok(_) => {
                self.messages.push(message);
                Ok(())
            }
            Err(error) if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                Err(SessionError::ContinuedElsewhere(self.id))
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn id(&self) -> i64 {
        self.id
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn recent_prompts(&self) -> Result<Vec<String>, SessionError> {
        let mut prompts = self
            .database
            .prepare(
                "SELECT json_extract(message, '$.content')
                 FROM messages JOIN sessions ON sessions.id = messages.session_id
                 WHERE json_extract(message, '$.role') = 'user'
                 AND sessions.project = (SELECT project FROM sessions WHERE id = ?1)
                 ORDER BY messages.rowid DESC
                 LIMIT ?2",
            )?
            .query_map([self.id, MAX_RECENT_PROMPTS], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        prompts.reverse();
        Ok(prompts)
    }

    pub fn unanswered_tool_calls(&self) -> Vec<ToolCall> {
        let mut answered = Vec::new();
        for message in self.messages.iter().rev() {
            match message {
                Message::Tool { tool_call_id, .. } => answered.push(tool_call_id),
                Message::Assistant { tool_calls, .. } => {
                    return tool_calls
                        .iter()
                        .filter(|call| !answered.contains(&&call.id))
                        .cloned()
                        .collect();
                }
                _ => break,
            }
        }
        Vec::new()
    }
}

fn open(path: &Path) -> Result<Connection, SessionError> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
        fs::set_permissions(directory, Permissions::from_mode(0o700))?;
    }
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;

    let mut database = Connection::open(path)?;
    database.busy_timeout(BUSY_TIMEOUT)?;
    database.pragma_update(None, "journal_mode", "WAL")?;
    database.pragma_update(None, "synchronous", "FULL")?;
    database.pragma_update(None, "foreign_keys", true)?;

    let migration = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match migration.pragma_query_value(None, "user_version", |row| row.get(0))? {
        0 => {
            migration.execute_batch(SCHEMA)?;
            migration.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        SCHEMA_VERSION => {}
        version => return Err(SessionError::UnsupportedSchema(version)),
    }
    migration.commit()?;
    Ok(database)
}

fn text(path: &Path) -> Result<&str, SessionError> {
    path.to_str().ok_or(SessionError::ProjectPath)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FunctionCall;
    use std::path::PathBuf;

    const PROJECT: &str = "/a";

    struct Fixture {
        _root: tempfile::TempDir,
        database: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            Self {
                database: root.path().join("data/barness.db"),
                _root: root,
            }
        }

        fn create(&self) -> Session {
            Session::create(&self.database, Path::new(PROJECT)).unwrap()
        }

        fn resume(&self) -> Option<Session> {
            Session::resume_latest(&self.database, Path::new(PROJECT)).unwrap()
        }
    }

    #[test]
    fn resumes_the_most_recently_used_session_of_the_project() {
        let fixture = Fixture::new();
        assert!(fixture.resume().is_none());
        let mut older = fixture.create();
        let mut newer = fixture.create();
        newer.append(Message::user("newer")).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        older.append(Message::user("older")).unwrap();
        let mut elsewhere = Session::create(&fixture.database, Path::new("/b")).unwrap();
        elsewhere.append(Message::user("elsewhere")).unwrap();
        fixture.create();

        let resumed = fixture.resume().unwrap();
        assert_eq!(resumed.id(), older.id());
        assert_eq!(resumed.messages(), [Message::user("older")]);
    }

    #[test]
    fn a_resumed_session_keeps_its_order() {
        let fixture = Fixture::new();
        fixture.create().append(Message::user("one")).unwrap();
        for text in ["two", "three"] {
            let mut session = fixture.resume().unwrap();
            session.append(Message::user(text)).unwrap();
        }
        assert_eq!(
            fixture.resume().unwrap().messages(),
            ["one", "two", "three"].map(Message::user)
        );
    }

    #[test]
    fn a_second_writer_is_rejected() {
        let fixture = Fixture::new();
        let mut first = fixture.create();
        first.append(Message::user("one")).unwrap();
        let mut second = fixture.resume().unwrap();
        first.append(Message::user("first")).unwrap();
        assert!(matches!(
            second.append(Message::user("second")),
            Err(SessionError::ContinuedElsewhere(_))
        ));
        assert_eq!(
            fixture.resume().unwrap().messages(),
            ["one", "first"].map(Message::user)
        );
    }

    #[test]
    fn recent_prompts_come_from_every_session_of_the_project() {
        let fixture = Fixture::new();
        let mut first = fixture.create();
        first.append(Message::system("ignored")).unwrap();
        first.append(Message::user("one")).unwrap();
        let mut elsewhere = Session::create(&fixture.database, Path::new("/b")).unwrap();
        elsewhere.append(Message::user("elsewhere")).unwrap();
        let mut second = fixture.create();
        second.append(Message::user("two")).unwrap();
        assert_eq!(second.recent_prompts().unwrap(), ["one", "two"]);
    }

    #[test]
    fn only_the_owner_can_read_the_database() {
        let fixture = Fixture::new();
        let mut session = fixture.create();
        session.append(Message::user("private")).unwrap();
        let directory = fixture.database.parent().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(directory), 0o700);
        for entry in fs::read_dir(directory).unwrap() {
            assert_eq!(mode(&entry.unwrap().path()), 0o600);
        }
    }

    #[test]
    fn an_unknown_schema_version_is_refused() {
        let fixture = Fixture::new();
        fixture
            .create()
            .database
            .pragma_update(None, "user_version", 99)
            .unwrap();
        assert!(matches!(
            Session::create(&fixture.database, Path::new(PROJECT)),
            Err(SessionError::UnsupportedSchema(99))
        ));
    }

    #[test]
    fn finds_tool_calls_that_never_got_a_result() {
        let fixture = Fixture::new();
        let calls = ["a", "b"].map(|id| ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read".into(),
                unvalidated_arguments: "{}".into(),
            },
        });
        let mut session = fixture.create();
        session
            .append(Message::Assistant {
                content: String::new(),
                reasoning: None,
                tool_calls: calls.to_vec(),
            })
            .unwrap();
        session
            .append(Message::tool_result(&calls[0], "done"))
            .unwrap();

        let mut resumed = fixture.resume().unwrap();
        assert_eq!(resumed.unanswered_tool_calls(), [calls[1].clone()]);
        resumed
            .append(Message::tool_result(&calls[1], "done"))
            .unwrap();
        assert!(resumed.unanswered_tool_calls().is_empty());
    }
}
