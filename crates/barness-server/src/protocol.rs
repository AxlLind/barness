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
    pub models: Vec<String>,
    pub default_model: String,
    pub recent_prompts: Vec<String>,
    pub found: FoundSkills,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Joined {
    pub session: i64,
    pub model_at_opening: String,
    pub history: Vec<Event>,
    pub last_outcome: Option<Outcome>,
    pub updates: Vec<Update>,
}

impl Joined {
    fn live_events(&self) -> impl DoubleEndedIterator<Item = &Event> {
        self.updates.iter().filter_map(|update| match update {
            Update::Progress(event) => Some(event),
            _ => None,
        })
    }

    pub fn model(&self) -> &str {
        self.live_events()
            .filter_map(|event| match event {
                Event::ModelChanged(model) => Some(model),
                _ => None,
            })
            .next_back()
            .unwrap_or(&self.model_at_opening)
    }

    pub fn mode(&self) -> Mode {
        self.history
            .iter()
            .chain(self.live_events())
            .filter_map(|event| match event {
                Event::ModeChanged(mode) => Some(*mode),
                _ => None,
            })
            .next_back()
            .unwrap_or_default()
    }

    pub fn record(&mut self, update: Update) {
        if let Some(earlier) = self.replaced_by(&update) {
            *earlier = update;
            return;
        }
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

    fn replaced_by(&mut self, update: &Update) -> Option<&mut Update> {
        let Some(Event::OutputChanged { id, command, .. }) = event_of(update) else {
            return None;
        };
        self.updates
            .iter_mut()
            .rev()
            .filter(|earlier| source_of(earlier) == source_of(update))
            .take_while(|earlier| {
                !matches!(event_of(earlier), Some(Event::ToolStarted { id: started, .. })
                    if started == id)
            })
            .find(|earlier| {
                matches!(event_of(earlier), Some(Event::OutputChanged { command: number, .. })
                    if number == command)
            })
    }
}

fn event_of(update: &Update) -> Option<&Event> {
    match update {
        Update::Progress(event) | Update::SubagentProgress { event, .. } => Some(event),
        _ => None,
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

    fn joined() -> Joined {
        Joined {
            session: 1,
            model_at_opening: String::new(),
            history: Vec::new(),
            last_outcome: None,
            updates: Vec::new(),
        }
    }

    #[test]
    fn only_the_newest_output_of_each_call_is_kept() {
        let started = || {
            Update::Progress(Event::ToolStarted {
                id: "a".into(),
                name: "shell".into(),
                arguments: String::new(),
                at: None,
            })
        };
        let output = |command, line: &str| Event::OutputChanged {
            id: "a".into(),
            command,
            end: line.into(),
        };
        let main = |command, line: &str| Update::Progress(output(command, line));
        let subagent = |line: &str| Update::SubagentProgress {
            session: 2,
            event: output(1, line),
        };
        let mut joined = joined();
        for update in [
            started(),
            main(1, "old"),
            main(2, "other"),
            subagent("old"),
            main(1, "new"),
            subagent("new"),
            started(),
            main(1, "next turn"),
        ] {
            joined.record(update);
        }
        assert_eq!(
            joined.updates,
            [
                started(),
                main(1, "new"),
                main(2, "other"),
                subagent("new"),
                started(),
                main(1, "next turn"),
            ]
        );
    }

    #[test]
    fn interleaved_text_is_joined_per_agent() {
        let delta = |text: &str| Event::Delta(Delta::Text(text.into()));
        let main = |text: &str| Update::Progress(delta(text));
        let subagent = |session, text: &str| Update::SubagentProgress {
            session,
            event: delta(text),
        };
        let mut joined = joined();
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
