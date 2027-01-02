use std::fs::{self, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use serde::{Deserialize, Serialize};

use crate::mode::Mode;
use crate::model::{Message, ToolCall};

const SCHEMA: &str = include_str!("schema.sql");
const SCHEMA_VERSION: i64 = 7;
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
    #[error("{0} was made by a different version of barness; delete it to start fresh")]
    DifferentSchema(PathBuf),
    #[error("there is no session {0} in this project")]
    NotFound(i64),
    #[error("there is no session {0}")]
    Unknown(i64),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Outcome {
    Finished,
    Cancelled,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: i64,
    pub project: PathBuf,
    pub last_outcome: Option<Outcome>,
    pub last_used: SystemTime,
    pub first_prompt: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Summary {
    text: String,
    position: usize,
    first_kept: usize,
}

enum Kind<'a> {
    Main,
    Orchestrator,
    Subagent { parent: i64, description: &'a str },
}

#[derive(Debug)]
pub struct Session {
    path: PathBuf,
    database: Connection,
    id: i64,
    messages: Vec<Message>,
    summary: Option<Summary>,
}

impl Session {
    pub fn create(path: &Path, project: &Path) -> Result<Self, SessionError> {
        Self::insert(path, project, Kind::Main)
    }

    pub fn create_orchestrator(path: &Path, folder: &Path) -> Result<i64, SessionError> {
        Ok(Self::insert(path, folder, Kind::Orchestrator)?.id)
    }

    pub fn create_child(&self, project: &Path, description: &str) -> Result<Self, SessionError> {
        let parent = self.id;
        Self::insert(
            &self.path,
            project,
            Kind::Subagent {
                parent,
                description,
            },
        )
    }

    fn insert(path: &Path, project: &Path, kind: Kind) -> Result<Self, SessionError> {
        let (parent, description) = match kind {
            Kind::Subagent {
                parent,
                description,
            } => (Some(parent), Some(description)),
            Kind::Main | Kind::Orchestrator => (None, None),
        };
        let is_orchestrator = matches!(kind, Kind::Orchestrator);
        let database = open(path)?;
        database.execute(
            "INSERT INTO sessions (parent_id, project, description, created_at, is_orchestrator)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                parent,
                text(project)?,
                description,
                now_ms(),
                is_orchestrator
            ],
        )?;
        let id = database.last_insert_rowid();
        Ok(Self {
            path: path.into(),
            id,
            database,
            messages: Vec::new(),
            summary: None,
        })
    }

    pub fn orchestrator(path: &Path) -> Result<Option<i64>, SessionError> {
        Ok(open(path)?.query_row(
            "SELECT max(id) FROM sessions WHERE is_orchestrator = 1",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn is_orchestrator(path: &Path, id: i64) -> Result<bool, SessionError> {
        Ok(open(path)?.query_row(
            "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = ?1 AND is_orchestrator = 1)",
            [id],
            |row| row.get(0),
        )?)
    }

    pub fn list(path: &Path, project: Option<&Path>) -> Result<Vec<SessionSummary>, SessionError> {
        let project = project.map(text).transpose()?;
        let summaries = open(path)?
            .prepare(
                "SELECT sessions.id, max(messages.created_at),
                        (SELECT json_extract(message, '$.content') FROM messages
                         WHERE session_id = sessions.id
                         AND json_extract(message, '$.role') = 'user'
                         ORDER BY position LIMIT 1),
                        sessions.outcome, sessions.project
                 FROM sessions JOIN messages ON messages.session_id = sessions.id
                 WHERE (?1 IS NULL OR sessions.project = ?1) AND sessions.parent_id IS NULL
                 GROUP BY sessions.id
                 ORDER BY max(messages.rowid) DESC",
            )?
            .query_map([project], |row| {
                let last_used = Duration::from_millis(row.get::<_, i64>(1)?.unsigned_abs());
                let summary = SessionSummary {
                    id: row.get(0)?,
                    project: row.get::<_, String>(4)?.into(),
                    last_outcome: None,
                    last_used: UNIX_EPOCH + last_used,
                    first_prompt: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                };
                Ok((summary, row.get(3)?))
            })?
            .map(|row| {
                let (summary, outcome) = row?;
                Ok(SessionSummary {
                    last_outcome: decoded(outcome)?,
                    ..summary
                })
            })
            .collect::<Result<_, SessionError>>()?;
        Ok(summaries)
    }

    pub fn resume(path: &Path, project: &Path, id: i64) -> Result<Self, SessionError> {
        let database = open(path)?;
        let exists: bool = database.query_row(
            "SELECT EXISTS (SELECT 1 FROM sessions
             WHERE id = ?1 AND project = ?2 AND parent_id IS NULL)",
            params![id, text(project)?],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(SessionError::NotFound(id));
        }
        let messages = database
            .prepare("SELECT message FROM messages WHERE session_id = ?1 ORDER BY position")?
            .query_map([id], |row| row.get::<_, String>(0))?
            .map(|message| Ok(serde_json::from_str(&message?)?))
            .collect::<Result<_, SessionError>>()?;
        let summary = database
            .query_row(
                "SELECT summary, position, first_kept_position FROM summaries
                 WHERE session_id = ?1 ORDER BY id DESC LIMIT 1",
                [id],
                |row| {
                    Ok(Summary {
                        text: row.get(0)?,
                        position: row.get::<_, i64>(1)? as usize,
                        first_kept: row.get::<_, i64>(2)? as usize,
                    })
                },
            )
            .optional()?;
        Ok(Self {
            path: path.into(),
            database,
            id,
            messages,
            summary,
        })
    }

    pub fn project_of(path: &Path, id: i64) -> Result<PathBuf, SessionError> {
        let project: Option<String> = open(path)?
            .query_row(
                "SELECT project FROM sessions WHERE id = ?1 AND parent_id IS NULL",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(project.ok_or(SessionError::Unknown(id))?.into())
    }

    pub fn start_run(&self) -> Result<(), SessionError> {
        self.set_outcome(None)
    }

    pub fn finish_run(&self, outcome: &Outcome) -> Result<(), SessionError> {
        self.set_outcome(Some(serde_json::to_string(outcome)?))
    }

    fn set_outcome(&self, outcome: Option<String>) -> Result<(), SessionError> {
        self.database.execute(
            "UPDATE sessions SET outcome = ?1 WHERE id = ?2",
            params![outcome, self.id],
        )?;
        Ok(())
    }

    pub fn last_outcome(&self) -> Result<Option<Outcome>, SessionError> {
        decoded(self.database.query_row(
            "SELECT outcome FROM sessions WHERE id = ?1",
            [self.id],
            |row| row.get(0),
        )?)
    }

    pub fn append(&mut self, message: Message) -> Result<(), SessionError> {
        self.database.execute(
            "INSERT INTO messages (session_id, position, created_at, message)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                self.id,
                self.messages.len() as i64,
                now_ms(),
                serde_json::to_string(&message)?
            ],
        )?;
        self.messages.push(message);
        Ok(())
    }

    pub fn summarize(&mut self, text: String, first_kept: usize) -> Result<(), SessionError> {
        let position = self.messages.len();
        self.database.execute(
            "INSERT INTO summaries (session_id, position, first_kept_position, created_at, summary)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![self.id, position as i64, first_kept as i64, now_ms(), text],
        )?;
        self.summary = Some(Summary {
            text,
            position,
            first_kept,
        });
        Ok(())
    }

    pub fn counted_tokens(&self) -> Option<(u32, &[Message])> {
        let start = self.summary.as_ref().map_or(0, |summary| summary.position);
        let messages = &self.messages[start..];
        messages
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, message)| match message {
                Message::Assistant { context_tokens, .. } => {
                    Some(((*context_tokens)?, &messages[index + 1..]))
                }
                _ => None,
            })
    }

    pub fn first_unsummarized(&self) -> usize {
        self.summary
            .as_ref()
            .map_or(1, |summary| summary.first_kept)
    }

    pub fn context(&self) -> Vec<Message> {
        let Some(Summary {
            text, first_kept, ..
        }) = &self.summary
        else {
            let mut context = self.messages.clone();
            order_results_like_their_calls(&mut context);
            return context;
        };
        let (summarized, kept) = self.messages.split_at(*first_kept);
        let (last_prompt, kept) = match kept {
            [Message::User { content }, rest @ ..] => (Some(content), rest),
            _ => {
                let last = summarized.iter().rev().find_map(|message| match message {
                    Message::User { content } => Some(content),
                    _ => None,
                });
                (last, kept)
            }
        };
        let mut handover = format!(
            "The earlier part of this conversation was replaced by this handover note:\n\n{text}"
        );
        if let Some(prompt) = last_prompt {
            handover.push_str(&format!(
                "\n\nThe user's last message up to this point, word for word:\n\n{prompt}"
            ));
        }
        let mut context = vec![self.messages[0].clone(), Message::user(handover)];
        let mode = last_mode(summarized);
        if mode != Mode::default() {
            context.push(Message::ModeChanged { mode });
        }
        context.extend_from_slice(kept);
        order_results_like_their_calls(&mut context);
        context
    }

    pub fn mode(&self) -> Mode {
        last_mode(&self.messages)
    }

    pub fn model(&self) -> Option<&str> {
        self.messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::ModelChanged { model } => Some(model.as_str()),
                _ => None,
            })
    }

    pub fn id(&self) -> i64 {
        self.id
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn recent_prompts(path: &Path, project: &Path) -> Result<Vec<String>, SessionError> {
        let mut prompts = open(path)?
            .prepare(
                "SELECT json_extract(message, '$.content')
                 FROM messages JOIN sessions ON sessions.id = messages.session_id
                 WHERE json_extract(message, '$.role') = 'user'
                 AND sessions.parent_id IS NULL
                 AND sessions.project = ?1
                 ORDER BY messages.rowid DESC
                 LIMIT ?2",
            )?
            .query_map(params![text(project)?, MAX_RECENT_PROMPTS], |row| {
                row.get(0)
            })?
            .collect::<Result<Vec<String>, _>>()?;
        prompts.reverse();
        Ok(prompts)
    }

    pub fn unreported_children(&self) -> Result<Vec<(i64, String)>, SessionError> {
        let mut children = self
            .database
            .prepare("SELECT id, description FROM sessions WHERE parent_id = ?1 ORDER BY id")?
            .query_map([self.id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<(i64, String)>, _>>()?;
        children.retain(|(child, _)| {
            !self.messages.iter().any(
                |message| matches!(message, Message::Report { session, .. } if session == child),
            )
        });
        Ok(children)
    }

    pub fn unended_commands(&self) -> Vec<u64> {
        let mut running = Vec::new();
        for message in &self.messages {
            match message {
                Message::Tool {
                    background_command: Some(started),
                    ..
                } => running.push(*started),
                Message::CommandEnded { command, .. } => running.retain(|id| id != command),
                _ => {}
            }
        }
        running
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

fn order_results_like_their_calls(messages: &mut [Message]) {
    let mut rest = messages;
    while let Some((message, after)) = rest.split_first_mut() {
        if let Message::Assistant { tool_calls, .. } = message {
            let results = after
                .iter()
                .take_while(|message| matches!(message, Message::Tool { .. }))
                .count();
            after[..results].sort_by_key(|result| {
                tool_calls.iter().position(|call| {
                    matches!(result, Message::Tool { tool_call_id, .. } if *tool_call_id == call.id)
                })
            });
        }
        rest = after;
    }
}

fn last_mode(messages: &[Message]) -> Mode {
    messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::ModeChanged { mode } => Some(*mode),
            _ => None,
        })
        .unwrap_or_default()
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

    let setup = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match setup.pragma_query_value(None, "user_version", |row| row.get(0))? {
        0 => {
            setup.execute_batch(SCHEMA)?;
            setup.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        SCHEMA_VERSION => {}
        _ => return Err(SessionError::DifferentSchema(path.into())),
    }
    setup.commit()?;
    Ok(database)
}

fn decoded(outcome: Option<String>) -> Result<Option<Outcome>, SessionError> {
    Ok(outcome
        .map(|outcome| serde_json::from_str(&outcome))
        .transpose()?)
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
    use crate::tools::success;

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
            let project = Path::new(PROJECT);
            let latest = Session::list(&self.database, Some(project)).unwrap();
            let id = latest.first()?.id;
            Some(Session::resume(&self.database, project, id).unwrap())
        }
    }

    #[test]
    fn plan_mode_survives_a_summary_and_is_announced_once() {
        let fixture = Fixture::new();
        let mut session = fixture.create();
        let plan = Message::ModeChanged { mode: Mode::Plan };
        let build = Message::ModeChanged { mode: Mode::Build };
        let answer = Message::Assistant {
            content: "answer".into(),
            reasoning: None,
            tool_calls: Vec::new(),
            context_tokens: None,
        };
        for message in [
            Message::system("rules"),
            plan.clone(),
            Message::user("look"),
            answer.clone(),
            Message::user("more"),
            answer.clone(),
            build.clone(),
            Message::user("go"),
        ] {
            session.append(message).unwrap();
        }
        assert_eq!(session.mode(), Mode::Build);
        session.summarize("note".into(), 4).unwrap();
        let kept = [plan, answer, build.clone(), Message::user("go")];
        assert_eq!(session.context()[2..], kept);
        session.summarize("note".into(), 6).unwrap();
        assert_eq!(session.context()[3..], [build, Message::user("go")]);
        session.summarize("note".into(), 7).unwrap();
        assert_eq!(session.context().len(), 2);
        drop(session);
        assert_eq!(fixture.resume().unwrap().mode(), Mode::Build);
    }

    #[test]
    fn resumes_the_most_recently_used_session_of_the_project() {
        let fixture = Fixture::new();
        assert!(fixture.resume().is_none());
        let mut older = fixture.create();
        let mut newer = fixture.create();
        newer.append(Message::user("newer")).unwrap();
        older.append(Message::user("older")).unwrap();
        let mut elsewhere = Session::create(&fixture.database, Path::new("/b")).unwrap();
        elsewhere.append(Message::user("elsewhere")).unwrap();
        fixture.create();
        let expected = older.id();
        drop(older);

        let resumed = fixture.resume().unwrap();
        assert_eq!(resumed.id(), expected);
        assert_eq!(resumed.messages(), [Message::user("older")]);

        let listed = Session::list(&fixture.database, Some(Path::new(PROJECT))).unwrap();
        let prompts: Vec<&str> = listed
            .iter()
            .map(|session| session.first_prompt.as_str())
            .collect();
        assert_eq!(prompts, ["older", "newer"]);
        assert!(matches!(
            Session::resume(&fixture.database, Path::new("/b"), expected),
            Err(SessionError::NotFound(_))
        ));

        let everywhere = Session::list(&fixture.database, None).unwrap();
        let projects: Vec<&Path> = everywhere
            .iter()
            .map(|session| session.project.as_path())
            .collect();
        assert_eq!(
            projects,
            [Path::new("/b"), Path::new(PROJECT), Path::new(PROJECT)]
        );
        assert_eq!(
            Session::project_of(&fixture.database, elsewhere.id()).unwrap(),
            Path::new("/b")
        );
        let child = elsewhere.create_child(Path::new("/b"), "look").unwrap();
        assert!(matches!(
            Session::project_of(&fixture.database, child.id()),
            Err(SessionError::Unknown(_))
        ));
    }

    #[test]
    fn the_newest_orchestrator_session_is_the_orchestrator() {
        let fixture = Fixture::new();
        assert_eq!(Session::orchestrator(&fixture.database).unwrap(), None);
        let first = Session::create_orchestrator(&fixture.database, Path::new("/o")).unwrap();
        fixture.create();
        assert_eq!(
            Session::orchestrator(&fixture.database).unwrap(),
            Some(first)
        );
        let second = Session::create_orchestrator(&fixture.database, Path::new("/o")).unwrap();
        assert_eq!(
            Session::orchestrator(&fixture.database).unwrap(),
            Some(second)
        );
        for session in [first, second] {
            assert!(Session::is_orchestrator(&fixture.database, session).unwrap());
        }
        let normal = fixture.create().id();
        assert!(!Session::is_orchestrator(&fixture.database, normal).unwrap());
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
    fn the_last_outcome_is_forgotten_when_a_new_run_starts() {
        let fixture = Fixture::new();
        let mut session = fixture.create();
        session.append(Message::user("one")).unwrap();
        for outcome in [
            Outcome::Finished,
            Outcome::Cancelled,
            Outcome::Failed("no model".into()),
        ] {
            session.start_run().unwrap();
            assert_eq!(fixture.resume().unwrap().last_outcome().unwrap(), None);
            session.finish_run(&outcome).unwrap();
            let listed = Session::list(&fixture.database, Some(Path::new(PROJECT))).unwrap();
            assert_eq!(listed[0].last_outcome, Some(outcome.clone()));
            let resumed = fixture.resume().unwrap();
            assert_eq!(resumed.last_outcome().unwrap(), Some(outcome));
        }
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
        assert_eq!(
            Session::recent_prompts(&fixture.database, Path::new(PROJECT)).unwrap(),
            ["one", "two"]
        );
    }

    #[test]
    fn subagent_sessions_are_not_resumed_and_their_prompts_are_not_recalled() {
        let fixture = Fixture::new();
        let mut parent = fixture.create();
        parent.append(Message::user("from me")).unwrap();
        let mut child = parent.create_child(Path::new(PROJECT), "look").unwrap();
        child.append(Message::user("from the parent")).unwrap();
        assert_eq!(
            Session::recent_prompts(&fixture.database, Path::new(PROJECT)).unwrap(),
            ["from me"]
        );
        let expected = parent.id();
        drop((parent, child));
        assert_eq!(fixture.resume().unwrap().id(), expected);
    }

    #[test]
    fn a_report_is_not_mistaken_for_the_last_request() {
        let fixture = Fixture::new();
        let mut session = fixture.create();
        let report = |content: &str| Message::Report {
            session: 2,
            description: "look".into(),
            content: content.into(),
            problem: None,
        };
        for message in [
            Message::system("system"),
            Message::user("my request"),
            report("early"),
            report("late"),
        ] {
            session.append(message).unwrap();
        }
        session.summarize("note".into(), 3).unwrap();
        let context = session.context();
        assert!(matches!(&context[1], Message::User { content }
            if content.ends_with("my request")));
        assert_eq!(context[2..], [report("late")]);
    }

    #[test]
    fn tokens_counted_before_a_summary_are_ignored() {
        let fixture = Fixture::new();
        let mut session = fixture.create();
        let answer = |context_tokens| Message::Assistant {
            content: "answer".into(),
            reasoning: None,
            tool_calls: Vec::new(),
            context_tokens,
        };
        let request = Message::user("request");
        session.append(Message::system("system")).unwrap();
        assert_eq!(session.counted_tokens(), None);
        session.append(answer(Some(20))).unwrap();
        session.append(request.clone()).unwrap();
        session.append(answer(None)).unwrap();
        let later = [request.clone(), answer(None)];
        assert_eq!(session.counted_tokens(), Some((20, &later[..])));

        session.summarize("note".into(), 1).unwrap();
        assert_eq!(session.counted_tokens(), None);
        drop(session);
        let mut resumed = fixture.resume().unwrap();
        assert_eq!(resumed.counted_tokens(), None);
        resumed.append(answer(Some(7))).unwrap();
        resumed.append(request.clone()).unwrap();
        assert_eq!(resumed.counted_tokens(), Some((7, &[request][..])));
    }

    #[test]
    fn only_the_owner_can_read_the_database() {
        let fixture = Fixture::new();
        let mut session = fixture.create();
        session.append(Message::user("private")).unwrap();
        let directory = fixture.database.parent().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(directory), 0o700);
        for suffix in ["", "-wal", "-shm"] {
            let file = format!("{}{suffix}", fixture.database.display());
            assert_eq!(mode(Path::new(&file)), 0o600);
        }
    }

    #[test]
    fn a_database_with_a_different_schema_is_refused() {
        let fixture = Fixture::new();
        fixture
            .create()
            .database
            .pragma_update(None, "user_version", 99)
            .unwrap();
        assert!(matches!(
            Session::create(&fixture.database, Path::new(PROJECT)),
            Err(SessionError::DifferentSchema(_))
        ));
    }

    #[test]
    fn a_summary_replaces_old_messages_in_the_context_but_not_in_the_log() {
        let fixture = Fixture::new();
        let mut session = fixture.create();
        let answer = |text: &str| Message::Assistant {
            content: text.into(),
            reasoning: None,
            tool_calls: Vec::new(),
            context_tokens: None,
        };
        let log = [
            Message::system("system"),
            Message::user("first request"),
            answer("one"),
            answer("two"),
            Message::user("second request"),
            answer("three"),
        ];
        for message in &log {
            session.append(message.clone()).unwrap();
        }
        assert_eq!(session.context(), log);

        for (first_kept, request, rest) in [
            (3, "first request", &log[3..]),
            (4, "second request", &log[5..]),
        ] {
            session
                .summarize(format!("note {first_kept}"), first_kept)
                .unwrap();
            drop(session);
            let resumed = fixture.resume().unwrap();
            assert_eq!(resumed.messages(), log);
            assert_eq!(resumed.first_unsummarized(), first_kept);
            let context = resumed.context();
            assert_eq!(context[0], log[0]);
            assert!(matches!(&context[1], Message::User { content }
                if content.contains(&format!("note {first_kept}")) && content.ends_with(request)));
            assert_eq!(&context[2..], rest);
            session = resumed;
        }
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
                context_tokens: None,
            })
            .unwrap();
        session
            .append(Message::tool_result(
                &calls[0],
                success("done".into()),
                None,
            ))
            .unwrap();
        drop(session);

        let mut resumed = fixture.resume().unwrap();
        assert_eq!(resumed.unanswered_tool_calls(), [calls[1].clone()]);
        resumed
            .append(Message::tool_result(
                &calls[1],
                success("done".into()),
                None,
            ))
            .unwrap();
        assert!(resumed.unanswered_tool_calls().is_empty());
    }
}
