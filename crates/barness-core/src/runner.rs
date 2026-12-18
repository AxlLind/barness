use std::pin::pin;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::agent::{Agent, AgentError, Event, drain};
use crate::model::Model;

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Message(String),
    Cancel,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Finished,
    Cancelled,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    Started(String),
    Progress(Event),
    Stopped {
        outcome: Outcome,
        unread: Vec<String>,
    },
}

#[derive(Debug)]
pub struct AgentHandle {
    session: i64,
    commands: UnboundedSender<Command>,
}

impl AgentHandle {
    pub fn session(&self) -> i64 {
        self.session
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

pub fn start<M: Model>(agent: Agent<M>) -> (AgentHandle, UnboundedReceiver<Update>) {
    let session = agent.session_id();
    let (commands, received) = unbounded_channel();
    let (updates, reported) = unbounded_channel();
    tokio::spawn(serve(agent, received, move |update| {
        let _ = updates.send(update);
    }));
    (AgentHandle { session, commands }, reported)
}

async fn serve<M: Model>(
    mut agent: Agent<M>,
    mut commands: UnboundedReceiver<Command>,
    report: impl Fn(Update) + Send + Sync,
) {
    while let Some(command) = commands.recv().await {
        let Command::Message(prompt) = command else {
            continue;
        };
        report(Update::Started(prompt.clone()));
        let (queue, mut queued) = unbounded_channel();
        let outcome = {
            let mut work = pin!(agent.send(
                &prompt,
                |event| report(Update::Progress(event)),
                &mut queued,
            ));
            loop {
                tokio::select! {
                    result = &mut work => break result.into(),
                    command = commands.recv() => match command {
                        Some(Command::Message(message)) => {
                            let _ = queue.send(message);
                        }
                        Some(Command::Cancel) | None => break Outcome::Cancelled,
                    }
                }
            }
        };
        agent.stop_subagents().await;
        let unread = drain(&mut queued);
        report(Update::Stopped { outcome, unread });
    }
}

impl From<Result<(), AgentError>> for Outcome {
    fn from(result: Result<(), AgentError>) -> Self {
        match result {
            Ok(()) => Self::Finished,
            Err(error) => Self::Failed(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tests::{Fixture, ScriptedModel, calls, says, shell, starts};
    use crate::model::{Message, Turn};

    const WAIT: &str = r#"{"command":"sleep 30","timeout_seconds":60}"#;

    fn start_scripted(
        fixture: &Fixture,
        turns: impl IntoIterator<Item = Turn>,
    ) -> (AgentHandle, UnboundedReceiver<Update>) {
        start(fixture.agent(ScriptedModel::new(turns)))
    }

    fn message(text: &str) -> Command {
        Command::Message(text.into())
    }

    async fn wait_for_tool(updates: &mut UnboundedReceiver<Update>) {
        while !matches!(
            updates.recv().await.unwrap(),
            Update::Progress(Event::ToolStarted { .. })
        ) {}
    }

    async fn wait_for_stop(updates: &mut UnboundedReceiver<Update>) -> Update {
        loop {
            let update = updates.recv().await.unwrap();
            if matches!(update, Update::Stopped { .. }) {
                return update;
            }
        }
    }

    fn stopped(outcome: Outcome, unread: &[&str]) -> Update {
        Update::Stopped {
            outcome,
            unread: unread.iter().map(|&text| text.to_owned()).collect(),
        }
    }

    #[tokio::test]
    async fn a_run_is_reported_from_start_to_stop() {
        let fixture = Fixture::new();
        let (agent, mut updates) = start_scripted(&fixture, [says("hi")]);
        agent.send(message("hello"));
        assert_eq!(
            updates.recv().await.unwrap(),
            Update::Started("hello".into())
        );
        let update = wait_for_stop(&mut updates).await;
        assert_eq!(update, stopped(Outcome::Finished, &[]));
    }

    #[tokio::test]
    async fn cancelling_returns_unread_messages_and_the_agent_stays_usable() {
        let fixture = Fixture::new();
        let (agent, mut updates) = start_scripted(&fixture, [calls("shell", WAIT), says("hi")]);
        agent.send(message("wait"));
        wait_for_tool(&mut updates).await;
        agent.send(message("first"));
        agent.send(message("second"));
        agent.send(Command::Cancel);
        let update = wait_for_stop(&mut updates).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &["first", "second"]));

        agent.send(message("again"));
        let update = wait_for_stop(&mut updates).await;
        assert_eq!(update, stopped(Outcome::Finished, &[]));
    }

    #[tokio::test]
    async fn a_parent_waiting_for_subagents_can_be_steered_and_cancelled() {
        let fixture = Fixture::new();
        let model = ScriptedModel::with_subagents(
            [
                starts("general"),
                says("waiting"),
                says("still waiting"),
                says("hi"),
            ],
            [shell("echo started > started; sleep 5; touch too-late")],
        );
        let (agent, mut updates) = start(fixture.agent(model));
        agent.send(message("go"));
        wait_for_tool(&mut updates).await;
        let started = fixture.project().join("started");
        while !started.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        agent.send(message("how is it going?"));
        let expected = Update::Progress(Event::UserMessage("how is it going?".into()));
        while updates.recv().await.unwrap() != expected {}
        agent.send(Command::Cancel);
        let update = wait_for_stop(&mut updates).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &[]));

        agent.send(message("again"));
        let update = wait_for_stop(&mut updates).await;
        assert_eq!(update, stopped(Outcome::Finished, &[]));
        let history = model.last_history();
        assert!(matches!(
            history.as_slice(),
            [.., Message::Report { content, .. }, Message::User { .. }]
                if content.contains("stopped before")
        ));
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        assert!(!fixture.project().join("too-late").exists());
    }

    #[tokio::test]
    async fn failures_are_reported() {
        let fixture = Fixture::new();
        let (agent, mut updates) = start_scripted(&fixture, []);
        agent.send(message("hello"));
        let update = wait_for_stop(&mut updates).await;
        assert!(matches!(
            update,
            Update::Stopped {
                outcome: Outcome::Failed(_),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn dropping_the_handle_stops_the_agent() {
        let fixture = Fixture::new();
        let (agent, mut updates) = start_scripted(&fixture, [calls("shell", WAIT)]);
        agent.send(message("wait"));
        wait_for_tool(&mut updates).await;
        drop(agent);
        let update = wait_for_stop(&mut updates).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &[]));
        assert_eq!(updates.recv().await, None);
    }
}
