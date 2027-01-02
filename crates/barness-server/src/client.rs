use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use barness_core::{Prompt, Update};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use crate::protocol::{
    Action, Command, Greeting, Joined, ListedSession, Project, Reply, Request, own_build, socket,
    write,
};

const MAX_START_TIME: Duration = Duration::from_secs(10);
const RETRY_INTERVAL: Duration = Duration::from_millis(50);
const UNIT: &str = "barness";

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("cannot talk to the barness server: {0}")]
    Io(#[from] io::Error),
    #[error("did not understand the barness server: {0}")]
    Message(#[from] serde_json::Error),
    #[error("the connection to the barness server was lost")]
    Closed,
    #[error("the barness server did not start: {0}\nsee journalctl --user --unit {UNIT}")]
    NotStarted(String),
    #[error("{0}")]
    Refused(String),
}

pub struct Client {
    folder: PathBuf,
    socket: PathBuf,
    pub(crate) build: u64,
}

pub(crate) struct Connection {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
    is_outdated: bool,
}

pub struct Conversation {
    pub joined: Joined,
    connection: Connection,
}

impl Client {
    pub fn new(runtime: PathBuf, folder: PathBuf) -> io::Result<Self> {
        Ok(Self {
            folder,
            socket: socket(&runtime),
            build: own_build()?,
        })
    }

    pub async fn orchestrate(&self, is_new: bool) -> Result<Conversation, ClientError> {
        let (joined, connection) = self.request(Request::Orchestrate { is_new }).await?;
        Ok(Conversation { joined, connection })
    }

    pub async fn sessions(&self) -> Result<Vec<ListedSession>, ClientError> {
        Ok(self.ask(Action::ListSessions).await?.0)
    }

    pub async fn all_sessions(&self) -> Result<Vec<ListedSession>, ClientError> {
        Ok(self.request(Request::AllSessions).await?.0)
    }

    pub async fn join(&self, session: i64) -> Result<Conversation, ClientError> {
        let (joined, connection) = self.request(Request::JoinSession(session)).await?;
        Ok(Conversation { joined, connection })
    }

    pub async fn project(&self) -> Result<Project, ClientError> {
        Ok(self.ask(Action::DescribeProject).await?.0)
    }

    pub async fn start(&self) -> Result<Conversation, ClientError> {
        let (joined, connection) = self.ask(Action::Start).await?;
        Ok(Conversation { joined, connection })
    }

    pub async fn resume(&self, session: i64) -> Result<Conversation, ClientError> {
        let (joined, connection) = self.ask(Action::Resume(session)).await?;
        Ok(Conversation { joined, connection })
    }

    async fn ask<T: DeserializeOwned>(
        &self,
        action: Action,
    ) -> Result<(T, Connection), ClientError> {
        let folder = self.folder.clone();
        self.request(Request::InProject { folder, action }).await
    }

    async fn request<T: DeserializeOwned>(
        &self,
        request: Request,
    ) -> Result<(T, Connection), ClientError> {
        let mut connection = self.connect().await?;
        write(&mut connection.writer, &request).await?;
        let reply: Reply<T> = connection.read().await?;
        Ok((reply.map_err(ClientError::Refused)?, connection))
    }

    async fn connect(&self) -> Result<Connection, ClientError> {
        let started = Instant::now();
        loop {
            if let Some(connection) = self.try_connect().await? {
                return Ok(connection);
            }
            let problem = launch().await?;
            if started.elapsed() > MAX_START_TIME {
                return Err(ClientError::NotStarted(problem));
            }
            tokio::time::sleep(RETRY_INTERVAL).await;
        }
    }

    pub(crate) async fn try_connect(&self) -> Result<Option<Connection>, ClientError> {
        let stream = match UnixStream::connect(&self.socket).await {
            Ok(stream) => stream,
            Err(error) => match error.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => return Ok(None),
                _ => return Err(error.into()),
            },
        };
        let (reader, writer) = stream.into_split();
        let mut connection = Connection {
            lines: BufReader::new(reader).lines(),
            writer,
            is_outdated: false,
        };
        let greeting: Greeting = match connection.read().await {
            Ok(greeting) => greeting,
            Err(ClientError::Closed | ClientError::Io(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        connection.is_outdated = greeting.build < self.build;
        if connection.is_outdated && !greeting.is_working {
            write(&mut connection.writer, &Request::QuitUnlessWorking).await?;
            let _ = connection.lines.next_line().await;
            return Ok(None);
        }
        Ok(Some(connection))
    }
}

impl Connection {
    async fn read<T: DeserializeOwned>(&mut self) -> Result<T, ClientError> {
        let line = self.lines.next_line().await?.ok_or(ClientError::Closed)?;
        Ok(serde_json::from_str(&line)?)
    }
}

impl Conversation {
    pub fn is_server_outdated(&self) -> bool {
        self.connection.is_outdated
    }

    pub async fn send(&mut self, prompt: Prompt) -> Result<(), ClientError> {
        self.command(Command::Send(prompt)).await
    }

    pub async fn deliver(mut self, prompt: Prompt) -> Result<(), ClientError> {
        let sent = prompt.text.clone();
        self.send(prompt).await?;
        loop {
            match self.next().await? {
                Update::Started {
                    prompt: Some(text), ..
                }
                | Update::PromptWaiting(text)
                    if text == sent =>
                {
                    return Ok(());
                }
                _ => {}
            }
        }
    }

    pub async fn cancel(&mut self) -> Result<(), ClientError> {
        self.command(Command::Cancel).await
    }

    pub async fn stop_command(&mut self, number: u64) -> Result<(), ClientError> {
        self.command(Command::StopBackground(number)).await
    }

    pub async fn attend(&mut self) -> Result<(), ClientError> {
        self.command(Command::Attend).await
    }

    pub async fn answer(&mut self, answers: Vec<String>) -> Result<(), ClientError> {
        self.command(Command::Answer(answers)).await
    }

    async fn command(&mut self, command: Command) -> Result<(), ClientError> {
        Ok(write(&mut self.connection.writer, &command).await?)
    }

    pub async fn next(&mut self) -> Result<Update, ClientError> {
        self.connection.read().await
    }
}

async fn launch() -> io::Result<String> {
    if cfg!(test) {
        return Err(io::Error::other("tests start their own servers"));
    }
    let output = tokio::process::Command::new("systemd-run")
        .args(["--user", "--quiet", "--collect", "--unit", UNIT, "--"])
        .arg(std::env::current_exe()?)
        .arg("serve")
        .stdin(Stdio::null())
        .output()
        .await?;
    Ok(String::from_utf8_lossy(&output.stderr).trim().into())
}
