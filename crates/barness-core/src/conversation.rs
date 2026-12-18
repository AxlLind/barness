use std::pin::pin;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::agent::{Agent, AgentError, Event, drain};
use crate::model::{Delta, Message, Model};
use crate::tools::ToolOutput;

enum Command {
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
pub struct Conversation {
    session: i64,
    history: Vec<Event>,
    commands: UnboundedSender<Command>,
    updates: UnboundedReceiver<Update>,
}

impl Conversation {
    pub(crate) fn start<M: Model>(agent: Agent<M>) -> Self {
        let session = agent.session_id();
        let history = agent.history().iter().flat_map(events_of).collect();
        let (commands, received) = unbounded_channel();
        let (reported, updates) = unbounded_channel();
        tokio::spawn(serve(agent, received, move |update| {
            let _ = reported.send(update);
        }));
        Self {
            session,
            history,
            commands,
            updates,
        }
    }

    pub fn session(&self) -> i64 {
        self.session
    }

    pub fn history(&self) -> &[Event] {
        &self.history
    }

    pub fn send(&self, message: impl Into<String>) {
        let _ = self.commands.send(Command::Message(message.into()));
    }

    pub fn cancel(&self) {
        let _ = self.commands.send(Command::Cancel);
    }

    pub async fn next(&mut self) -> Option<Update> {
        self.updates.recv().await
    }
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

fn events_of(message: &Message) -> Vec<Event> {
    match message {
        Message::System { .. } => Vec::new(),
        Message::User { content } => vec![Event::UserMessage(content.clone())],
        Message::Assistant {
            content,
            tool_calls,
            ..
        } => {
            let calls = tool_calls.iter().map(|call| Event::ToolStarted {
                name: call.function.name.clone(),
                arguments: call.function.unvalidated_arguments.clone(),
            });
            let text = Event::Delta(Delta::Text(content.clone()));
            std::iter::once(text).chain(calls).collect()
        }
        Message::Tool { content, .. } => vec![Event::ToolFinished(ToolOutput {
            content: content.clone(),
            is_error: false,
        })],
        Message::Report { session, content } => {
            let task = content.lines().next().unwrap_or_default();
            vec![Event::SubagentFinished {
                session: *session,
                description: task.trim_start_matches("Task: ").into(),
                problem: None,
            }]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tests::{Fixture, ScriptedModel, calls, says, shell, starts};
    use crate::model::Turn;
    use crate::session::{Session, SessionError};
    use std::time::Duration;

    const WAIT: &str = r#"{"command":"sleep 30","timeout_seconds":60}"#;

    fn start(fixture: &Fixture, turns: impl IntoIterator<Item = Turn>) -> Conversation {
        Conversation::start(fixture.agent(ScriptedModel::new(turns)))
    }

    async fn wait_for_tool(conversation: &mut Conversation) {
        while !matches!(
            conversation.next().await.unwrap(),
            Update::Progress(Event::ToolStarted { .. })
        ) {}
    }

    async fn wait_for_stop(conversation: &mut Conversation) -> Update {
        loop {
            let update = conversation.next().await.unwrap();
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
        let mut conversation = start(&fixture, [says("hi")]);
        conversation.send("hello");
        assert_eq!(
            conversation.next().await.unwrap(),
            Update::Started("hello".into())
        );
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Finished, &[]));
    }

    #[tokio::test]
    async fn cancelling_returns_unread_messages_and_the_agent_stays_usable() {
        let fixture = Fixture::new();
        let mut conversation = start(&fixture, [calls("shell", WAIT), says("hi")]);
        conversation.send("wait");
        wait_for_tool(&mut conversation).await;
        conversation.send("first");
        conversation.send("second");
        conversation.cancel();
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &["first", "second"]));

        conversation.send("again");
        let update = wait_for_stop(&mut conversation).await;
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
        let mut conversation = Conversation::start(fixture.agent(model));
        conversation.send("go");
        wait_for_tool(&mut conversation).await;
        let started = fixture.project().join("started");
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        conversation.send("how is it going?");
        let expected = Update::Progress(Event::UserMessage("how is it going?".into()));
        while conversation.next().await.unwrap() != expected {}
        conversation.cancel();
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &[]));

        conversation.send("again");
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Finished, &[]));
        let history = model.last_history();
        assert!(matches!(
            history.as_slice(),
            [.., Message::Report { content, .. }, Message::User { .. }]
                if content.contains("stopped before")
        ));
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!fixture.project().join("too-late").exists());
    }

    #[tokio::test]
    async fn failures_are_reported() {
        let fixture = Fixture::new();
        let mut conversation = start(&fixture, []);
        conversation.send("hello");
        let update = wait_for_stop(&mut conversation).await;
        assert!(matches!(
            update,
            Update::Stopped {
                outcome: Outcome::Failed(_),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn dropping_the_conversation_stops_its_commands() {
        let fixture = Fixture::new();
        let mut conversation = start(&fixture, [shell("sleep 1; touch too-late")]);
        conversation.send("wait");
        wait_for_tool(&mut conversation).await;
        drop(conversation);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!fixture.project().join("too-late").exists());
    }

    #[tokio::test]
    async fn history_is_told_in_events() {
        let fixture = Fixture::new();
        let mut first = start(&fixture, [shell("echo hi"), says("done")]);
        assert!(first.history().is_empty());
        first.send("go");
        wait_for_stop(&mut first).await;
        let database = fixture.database();
        let id = first.session();
        drop(first);
        while matches!(
            Session::resume(&database, fixture.project(), id),
            Err(SessionError::InUse(_))
        ) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let again = start(&fixture, []);
        let text = |text: &str| Event::Delta(Delta::Text(text.into()));
        assert!(matches!(
            again.history(),
            [prompt, nothing, Event::ToolStarted { .. }, Event::ToolFinished(output), answer]
                if *prompt == Event::UserMessage("go".into())
                    && *nothing == text("")
                    && output.content.starts_with("hi")
                    && *answer == text("done")
        ));
    }

    #[test]
    fn reports_name_their_task_and_the_system_prompt_is_hidden() {
        let report = Message::Report {
            session: 7,
            content: "Task: look\n\nfound".into(),
        };
        let expected = Event::SubagentFinished {
            session: 7,
            description: "look".into(),
            problem: None,
        };
        assert_eq!(events_of(&report), [expected]);
        assert_eq!(events_of(&Message::system("hidden")), []);
    }
}
