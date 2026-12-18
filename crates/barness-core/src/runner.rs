use std::pin::pin;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::agent::{Agent, AgentError, Event, StopReason, drain};
use crate::model::Model;

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Message(String),
    Cancel,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Finished,
    ResponseTooLong,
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

#[derive(Debug, Clone, PartialEq)]
pub struct SessionUpdate {
    pub session: i64,
    pub update: Update,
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

pub fn start<M: Model>(agent: Agent<M>, updates: UnboundedSender<SessionUpdate>) -> AgentHandle {
    let session = agent.session_id();
    let (commands, received) = unbounded_channel();
    tokio::spawn(serve(agent, received, move |update| {
        let _ = updates.send(SessionUpdate { session, update });
    }));
    AgentHandle { session, commands }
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

impl From<Result<StopReason, AgentError>> for Outcome {
    fn from(result: Result<StopReason, AgentError>) -> Self {
        match result {
            Ok(StopReason::Finished) => Self::Finished,
            Ok(StopReason::ResponseTooLong) => Self::ResponseTooLong,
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
        updates: &UnboundedSender<SessionUpdate>,
    ) -> AgentHandle {
        start(fixture.agent(ScriptedModel::new(turns)), updates.clone())
    }

    fn message(text: &str) -> Command {
        Command::Message(text.into())
    }

    async fn wait_for_tool(updates: &mut UnboundedReceiver<SessionUpdate>) -> i64 {
        loop {
            let SessionUpdate { session, update } = updates.recv().await.unwrap();
            if matches!(update, Update::Progress(Event::ToolStarted { .. })) {
                return session;
            }
        }
    }

    async fn wait_for_stop(updates: &mut UnboundedReceiver<SessionUpdate>) -> (i64, Update) {
        loop {
            let SessionUpdate { session, update } = updates.recv().await.unwrap();
            if matches!(update, Update::Stopped { .. }) {
                return (session, update);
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
        let (sender, mut updates) = unbounded_channel();
        let agent = start_scripted(&fixture, [says("hi")], &sender);
        agent.send(message("hello"));
        assert_eq!(
            updates.recv().await.unwrap(),
            SessionUpdate {
                session: agent.session(),
                update: Update::Started("hello".into()),
            }
        );
        let (_, update) = wait_for_stop(&mut updates).await;
        assert_eq!(update, stopped(Outcome::Finished, &[]));
    }

    #[tokio::test]
    async fn cancelling_returns_unread_messages_and_the_agent_stays_usable() {
        let fixture = Fixture::new();
        let (sender, mut updates) = unbounded_channel();
        let agent = start_scripted(&fixture, [calls("shell", WAIT), says("hi")], &sender);
        agent.send(message("wait"));
        wait_for_tool(&mut updates).await;
        agent.send(message("first"));
        agent.send(message("second"));
        agent.send(Command::Cancel);
        let (_, update) = wait_for_stop(&mut updates).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &["first", "second"]));

        agent.send(message("again"));
        let (_, update) = wait_for_stop(&mut updates).await;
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
        let (sender, mut updates) = unbounded_channel();
        let agent = start(fixture.agent(model), sender);
        agent.send(message("go"));
        wait_for_tool(&mut updates).await;
        let started = fixture.project().join("started");
        while !started.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        agent.send(message("how is it going?"));
        let expected = Update::Progress(Event::UserMessage("how is it going?".into()));
        while updates.recv().await.unwrap().update != expected {}
        agent.send(Command::Cancel);
        let (_, update) = wait_for_stop(&mut updates).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &[]));

        agent.send(message("again"));
        let (_, update) = wait_for_stop(&mut updates).await;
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
    async fn agents_run_at_the_same_time_and_are_cancelled_separately() {
        let (one, other) = (Fixture::new(), Fixture::new());
        other.skip_session_id();
        let (sender, mut updates) = unbounded_channel();
        let first = start_scripted(&one, [calls("shell", WAIT)], &sender);
        let second = start_scripted(&other, [calls("shell", WAIT)], &sender);
        assert_ne!(first.session(), second.session());
        first.send(message("wait"));
        second.send(message("wait"));
        let working = [
            wait_for_tool(&mut updates).await,
            wait_for_tool(&mut updates).await,
        ];
        assert!(working.contains(&first.session()) && working.contains(&second.session()));

        for agent in [second, first] {
            agent.send(Command::Cancel);
            let expected = (agent.session(), stopped(Outcome::Cancelled, &[]));
            assert_eq!(wait_for_stop(&mut updates).await, expected);
        }
    }

    #[tokio::test]
    async fn failures_are_reported() {
        let fixture = Fixture::new();
        let (sender, mut updates) = unbounded_channel();
        let agent = start_scripted(&fixture, [], &sender);
        agent.send(message("hello"));
        let (_, update) = wait_for_stop(&mut updates).await;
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
        let (sender, mut updates) = unbounded_channel();
        let agent = start_scripted(&fixture, [calls("shell", WAIT)], &sender);
        drop(sender);
        agent.send(message("wait"));
        wait_for_tool(&mut updates).await;
        drop(agent);
        let (_, update) = wait_for_stop(&mut updates).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &[]));
        assert_eq!(updates.recv().await, None);
    }
}
