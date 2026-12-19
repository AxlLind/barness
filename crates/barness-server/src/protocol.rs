use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use std::{env, fs, io};

use barness_core::{Delta, Event, Outcome, SessionSummary, Update};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::net::unix::OwnedWriteHalf;

pub type Reply<T> = Result<T, String>;

#[derive(Serialize, Deserialize)]
pub struct Greeting {
    pub build: u64,
    pub is_working: bool,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    QuitUnlessWorking,
    InProject { folder: PathBuf, action: Action },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum Action {
    ListSessions,
    RecentPrompts,
    Start,
    Resume(i64),
}

#[derive(Serialize, Deserialize)]
pub enum Command {
    Send(String),
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListedSession {
    pub summary: SessionSummary,
    pub is_working: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Joined {
    pub session: i64,
    pub project: PathBuf,
    pub history: Vec<Event>,
    pub last_outcome: Option<Outcome>,
    pub updates: Vec<Update>,
}

impl Joined {
    pub fn record(&mut self, update: Update) {
        use Update::Progress;
        match (self.updates.last_mut(), &update) {
            (
                Some(Progress(Event::Delta(Delta::Text(written)))),
                Progress(Event::Delta(Delta::Text(new))),
            )
            | (
                Some(Progress(Event::Delta(Delta::Reasoning(written)))),
                Progress(Event::Delta(Delta::Reasoning(new))),
            ) => written.push_str(new),
            _ => self.updates.push(update),
        }
    }
}

pub fn line(message: &impl Serialize) -> io::Result<String> {
    Ok(serde_json::to_string(message)? + "\n")
}

pub async fn write(writer: &mut OwnedWriteHalf, message: &impl Serialize) -> io::Result<()> {
    writer.write_all(line(message)?.as_bytes()).await
}

pub fn socket(runtime: &Path) -> PathBuf {
    runtime.join("barness.sock")
}

pub fn own_build() -> io::Result<u64> {
    let modified = fs::metadata(env::current_exe()?)?.modified()?;
    let age = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
    Ok(age.as_millis() as u64)
}
