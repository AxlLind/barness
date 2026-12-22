use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use barness_core::{
    BARNESS_LABEL, Harness, HarnessError, ORCHESTRATOR_LABEL, Outcome, Prompt, ServerAccess,
    SessionSummary, all_sessions, project_of,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::sync::mpsc::unbounded_channel;

use crate::open_sessions::{NeedsInput, OpenSessions, Visit};
use crate::protocol::{
    Action, Command, Greeting, ListedSession, Project, Reply, Request, own_build, socket, write,
};

const PAUSE_AFTER_FAILED_ACCEPT: Duration = Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("another barness server is already running")]
    AlreadyRunning,
    #[error("cannot open the server's socket: {0}")]
    Socket(#[from] io::Error),
}

struct Server {
    home: PathBuf,
    build: u64,
    open_sessions: OpenSessions,
    quit: Notify,
    access: ServerAccess,
}

pub async fn serve(home: &Path, runtime: &Path) -> Result<(), ServerError> {
    let _lock = lock(&runtime.join("barness.lock"))?;
    let socket = socket(runtime);
    if socket.exists() {
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    let (needing_input, mut needs_input) = unbounded_channel();
    let server = Arc::new(Server {
        home: home.into(),
        build: own_build()?,
        open_sessions: OpenSessions::new(needing_input),
        quit: Notify::new(),
        access: ServerAccess {
            socket: socket.clone(),
            program: std::env::current_exe()?,
        },
    });
    loop {
        tokio::select! {
            () = server.quit.notified() => break,
            Some(needs_input) = needs_input.recv() => {
                let server = server.clone();
                tokio::spawn(async move { server.report(&needs_input) });
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let server = server.clone();
                    tokio::spawn(async move { server.receive(stream).await });
                }
                Err(_) => tokio::time::sleep(PAUSE_AFTER_FAILED_ACCEPT).await,
            }
        }
    }
    fs::remove_file(&socket)?;
    Ok(())
}

fn lock(path: &Path) -> Result<File, ServerError> {
    let file = File::create(path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(ServerError::AlreadyRunning),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

impl Server {
    async fn receive(&self, stream: UnixStream) -> io::Result<()> {
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let greeting = Greeting {
            build: self.build,
            is_working: self.open_sessions.is_any_busy(),
        };
        write(&mut writer, &greeting).await?;
        let Some(request) = lines.next_line().await? else {
            return Ok(());
        };
        let (is_from_orchestrator, request) = match serde_json::from_str(&request)? {
            Request::FromOrchestrator(request) => (true, *request),
            request => (false, request),
        };
        let opened = match request {
            Request::QuitUnlessWorking if is_from_orchestrator => return Ok(()),
            Request::FromOrchestrator(_) => {
                return write(&mut writer, &refusal("the request is wrapped twice")).await;
            }
            Request::Orchestrate { .. } if is_from_orchestrator => {
                return write(&mut writer, &refusal("the orchestrator cannot open itself")).await;
            }
            Request::QuitUnlessWorking => {
                if !self.open_sessions.is_any_busy() {
                    self.quit.notify_one();
                }
                return Ok(());
            }
            Request::AllSessions => {
                let sessions = all_sessions(&self.home).map(|sessions| self.listed(sessions));
                return write(&mut writer, &sessions.map_err(|error| error.to_string())).await;
            }
            Request::Orchestrate { is_new } => Harness::orchestrator(&self.home, is_new)
                .map(|(harness, session)| (harness, Some(session))),
            Request::JoinSession(session) => project_of(&self.home, session)
                .and_then(|project| Harness::open(&self.home, &project))
                .map(|harness| (harness, Some(session))),
            Request::InProject { folder, action } => {
                let harness = match Harness::open(&self.home, &folder) {
                    Ok(harness) => harness,
                    Err(error) => return write(&mut writer, &refused(&error)).await,
                };
                match action {
                    Action::ListSessions => {
                        return write(&mut writer, &self.sessions(&harness)).await;
                    }
                    Action::DescribeProject => {
                        let project = harness.recent_prompts().map(|recent_prompts| Project {
                            folder: harness.project().into(),
                            recent_prompts,
                            found: harness.skills(),
                        });
                        let project = project.map_err(|error| error.to_string());
                        return write(&mut writer, &project).await;
                    }
                    Action::Start => Ok((harness, None)),
                    Action::Resume(session) => Ok((harness, Some(session))),
                }
            }
        };
        let (harness, session) = match opened {
            Ok((harness, session)) => (harness.with_server(self.access.clone()), session),
            Err(error) => return write(&mut writer, &refused(&error)).await,
        };
        if is_from_orchestrator
            && let Some(session) = session
            && Harness::is_orchestrator(&self.home, session).unwrap_or(true)
        {
            return write(&mut writer, &refusal("the orchestrator cannot join itself")).await;
        }
        let (visits, mut unread) = match self.open_sessions.join(&harness, session) {
            Ok(joined) => joined,
            Err(error) => return write(&mut writer, &refused(&error)).await,
        };
        let writing = tokio::spawn(async move {
            while let Some(line) = unread.recv().await {
                if writer.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(command) = serde_json::from_str(&line) else {
                break;
            };
            let command = match command {
                Command::Send(prompt) if is_from_orchestrator => Command::Send(Prompt {
                    text: format!("{ORCHESTRATOR_LABEL} {}", prompt.text),
                    ..prompt
                }),
                command => command,
            };
            let _ = visits.send(Visit::Command(command));
        }
        writing.abort();
        let _ = writing.await;
        let _ = visits.send(Visit::Leave);
        Ok(())
    }

    fn report(&self, needs_input: &NeedsInput) {
        if let Err(error) = self.tell_orchestrator(needs_input) {
            let session = needs_input.session;
            eprintln!("cannot tell the orchestrator that session {session} needs input: {error}");
        }
    }

    fn tell_orchestrator(&self, needs_input: &NeedsInput) -> Result<(), HarnessError> {
        let NeedsInput { session, outcome } = needs_input;
        if Harness::orchestrator_session(&self.home)?.is_none()
            || Harness::is_orchestrator(&self.home, *session)?
        {
            return Ok(());
        }
        let (harness, orchestrator) = Harness::orchestrator(&self.home, false)?;
        let harness = harness.with_server(self.access.clone());
        let (visits, _) = self.open_sessions.join(&harness, Some(orchestrator))?;
        let project = project_of(&self.home, *session)?;
        let text = describe_needs_input(*session, &project, outcome);
        let _ = visits.send(Visit::Notify(text));
        let _ = visits.send(Visit::Leave);
        Ok(())
    }

    fn sessions(&self, harness: &Harness) -> Reply<Vec<ListedSession>> {
        let sessions = harness.sessions().map_err(|error| error.to_string())?;
        Ok(self.listed(sessions))
    }

    fn listed(&self, sessions: Vec<SessionSummary>) -> Vec<ListedSession> {
        sessions
            .into_iter()
            .map(|summary| ListedSession {
                is_working: self.open_sessions.is_working(summary.id),
                commands: self.open_sessions.commands(summary.id),
                is_waiting: self.open_sessions.is_waiting(summary.id),
                summary,
            })
            .collect()
    }
}

fn describe_needs_input(session: i64, project: &Path, outcome: &Outcome) -> String {
    let outcome = match outcome {
        Outcome::Finished => "it finished".into(),
        Outcome::Failed(problem) => format!("it failed: {problem}"),
        Outcome::Cancelled => "it was stopped".into(),
    };
    format!(
        "{BARNESS_LABEL} Session {session} in {} needs input: {outcome}. \
         Run barness read {session} to see its answer.",
        project.display()
    )
}

fn refused(error: &HarnessError) -> Reply<()> {
    refusal(&error.to_string())
}

fn refusal(reason: &str) -> Reply<()> {
    Err(reason.into())
}
