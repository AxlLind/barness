use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use std::{env, fs, io};

use barness_core::{
    Delta, Event, FoundSkills, Mode, Outcome, Prompt, SOCKET, SessionSummary, Update,
};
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
    AllSessions,
    JoinSession(i64),
    Orchestrate { is_new: bool },
    InProject { folder: PathBuf, action: Action },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum Action {
    ListSessions,
    DescribeProject,
    Start,
    Resume(i64),
}

#[derive(Serialize, Deserialize)]
pub enum Command {
    Send(Prompt),
    Cancel,
    StopBackground(u64),
    Attend,
    Answer(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListedSession {
    pub summary: SessionSummary,
    pub is_working: bool,
    pub commands: usize,
    pub is_waiting: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Project {
    pub folder: PathBuf,
    pub recent_prompts: Vec<String>,
    pub found: FoundSkills,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Joined {
    pub session: i64,
    pub history: Vec<Event>,
    pub last_outcome: Option<Outcome>,
    pub updates: Vec<Update>,
}

impl Joined {
    pub fn mode(&self) -> Mode {
        let updates = self.updates.iter().filter_map(|update| match update {
            Update::Progress(event) => Some(event),
            _ => None,
        });
        self.history
            .iter()
            .chain(updates)
            .filter_map(|event| match event {
                Event::ModeChanged(mode) => Some(*mode),
                _ => None,
            })
            .next_back()
            .unwrap_or_default()
    }

    pub fn record(&mut self, update: Update) {
        let Some((source, delta)) = delta_of(&update) else {
            self.updates.push(update);
            return;
        };
        let last = self
            .updates
            .iter_mut()
            .rev()
            .find(|earlier| source_of(earlier) == source);
        match (last.and_then(text_of), delta) {
            (Some(Delta::Text(written)), Delta::Text(new))
            | (Some(Delta::Reasoning(written)), Delta::Reasoning(new)) => written.push_str(new),
            _ => self.updates.push(update),
        }
    }
}

fn source_of(update: &Update) -> Option<i64> {
    match update {
        Update::SubagentProgress { session, .. } => Some(*session),
        _ => None,
    }
}

fn delta_of(update: &Update) -> Option<(Option<i64>, &Delta)> {
    match update {
        Update::Progress(Event::Delta(delta))
        | Update::SubagentProgress {
            event: Event::Delta(delta),
            ..
        } => Some((source_of(update), delta)),
        _ => None,
    }
}

fn text_of(update: &mut Update) -> Option<&mut Delta> {
    match update {
        Update::Progress(Event::Delta(delta))
        | Update::SubagentProgress {
            event: Event::Delta(delta),
            ..
        } => Some(delta),
        _ => None,
    }
}

pub fn line(message: &impl Serialize) -> io::Result<String> {
    Ok(serde_json::to_string(message)? + "\n")
}

pub async fn write(writer: &mut OwnedWriteHalf, message: &impl Serialize) -> io::Result<()> {
    writer.write_all(line(message)?.as_bytes()).await
}

pub fn socket(runtime: &Path) -> PathBuf {
    runtime.join(SOCKET)
}

pub fn own_build() -> io::Result<u64> {
    let modified = fs::metadata(env::current_exe()?)?.modified()?;
    let age = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
    Ok(age.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_text_is_joined_per_agent() {
        let delta = |text: &str| Event::Delta(Delta::Text(text.into()));
        let main = |text: &str| Update::Progress(delta(text));
        let subagent = |session, text: &str| Update::SubagentProgress {
            session,
            event: delta(text),
        };
        let mut joined = Joined {
            session: 1,
            history: Vec::new(),
            last_outcome: None,
            updates: Vec::new(),
        };
        for update in [
            main("a"),
            subagent(2, "x"),
            main("b"),
            subagent(3, "y"),
            subagent(2, "z"),
            Update::Progress(Event::EmptyAnswer),
            main("c"),
        ] {
            joined.record(update);
        }
        assert_eq!(
            joined.updates,
            [
                main("ab"),
                subagent(2, "xz"),
                subagent(3, "y"),
                Update::Progress(Event::EmptyAnswer),
                main("c"),
            ]
        );
    }
}
