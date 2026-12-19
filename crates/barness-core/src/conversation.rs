use std::pin::pin;
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::agent::{Agent, AgentError, Event, drain};
use crate::model::{Delta, Message, Model};
use crate::session::{Outcome, SessionError};
use crate::tools::ToolOutput;

enum Command {
    Message(String, Arc<()>),
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Update {
    Started {
        prompt: String,
        at: SystemTime,
    },
    Progress(Event),
    SubagentProgress {
        session: i64,
        event: Event,
    },
    Stopped {
        outcome: Outcome,
        unread: Vec<String>,
    },
}

#[derive(Debug)]
pub struct Conversation {
    session: i64,
    history: Vec<Event>,
    last_outcome: Option<Outcome>,
    unhandled: Arc<()>,
    commands: UnboundedSender<Command>,
    updates: UnboundedReceiver<Update>,
}

impl Conversation {
    pub(crate) fn start<M: Model>(agent: Agent<M>) -> Result<Self, SessionError> {
        let session = agent.session().id();
        let history = agent.session().messages();
        let history = history.iter().flat_map(events_of).collect();
        let last_outcome = agent.session().last_outcome()?;
        let (commands, received) = unbounded_channel();
        let (reported, updates) = unbounded_channel();
        tokio::spawn(serve(agent, received, move |update| {
            let _ = reported.send(update);
        }));
        Ok(Self {
            session,
            history,
            last_outcome,
            unhandled: Arc::new(()),
            commands,
            updates,
        })
    }

    pub fn session(&self) -> i64 {
        self.session
    }

    pub fn history(&self) -> &[Event] {
        &self.history
    }

    pub fn last_outcome(&self) -> Option<&Outcome> {
        self.last_outcome.as_ref()
    }

    pub fn is_working(&self) -> bool {
        Arc::strong_count(&self.unhandled) > 1
    }

    pub fn send(&self, message: impl Into<String>) {
        let command = Command::Message(message.into(), self.unhandled.clone());
        let _ = self.commands.send(command);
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
    let (subagent_events, mut from_subagents) = unbounded_channel();
    agent.report_subagents_to(subagent_events);
    while let Some(command) = commands.recv().await {
        let Command::Message(prompt, unhandled) = command else {
            continue;
        };
        let mut handled = vec![unhandled];
        report(Update::Started {
            prompt: prompt.clone(),
            at: SystemTime::now(),
        });
        let (queue, mut queued) = unbounded_channel();
        let mut unfinished_answer = String::new();
        let outcome = {
            let mut work = pin!(agent.send(
                &prompt,
                |event| {
                    follow_answer(&mut unfinished_answer, &event);
                    report(Update::Progress(event));
                },
                &mut queued,
            ));
            loop {
                tokio::select! {
                    biased;
                    Some((session, event)) = from_subagents.recv() => {
                        report(Update::SubagentProgress { session, event });
                    }
                    result = &mut work => break result.into(),
                    command = commands.recv() => match command {
                        Some(Command::Message(message, unhandled)) => {
                            handled.push(unhandled);
                            let _ = queue.send(message);
                        }
                        Some(Command::Cancel) | None => break Outcome::Cancelled,
                    }
                }
            }
        };
        agent.stop_subagents().await;
        while let Ok((session, event)) = from_subagents.try_recv() {
            report(Update::SubagentProgress { session, event });
        }
        let unread = drain(&mut queued);
        let saved = agent
            .keep_unfinished_answer(&unfinished_answer)
            .and_then(|()| agent.session().finish_run(&outcome));
        let outcome = match saved {
            Ok(()) => outcome,
            Err(error) => Outcome::Failed(error.to_string()),
        };
        drop(handled);
        report(Update::Stopped { outcome, unread });
    }
}

fn follow_answer(unfinished: &mut String, event: &Event) {
    match event {
        Event::Delta(Delta::Text(text)) => unfinished.push_str(text),
        Event::ContextUsed(_) | Event::Retrying { .. } => unfinished.clear(),
        _ => {}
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
    use std::time::Duration;

    const WAIT: &str = r#"{"command":"sleep 30","timeout_seconds":60}"#;

    fn start(fixture: &Fixture, turns: impl IntoIterator<Item = Turn>) -> Conversation {
        Conversation::start(fixture.agent(ScriptedModel::new(turns))).unwrap()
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
        assert!(matches!(
            conversation.next().await.unwrap(),
            Update::Started { prompt, .. } if prompt == "hello"
        ));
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
        assert!(!conversation.is_working());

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
        let mut conversation = Conversation::start(fixture.agent(model)).unwrap();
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
    async fn the_work_of_a_subagent_can_be_followed_until_it_finishes() {
        let fixture = Fixture::new();
        let model = ScriptedModel::with_subagents(
            [starts("general"), says("waiting"), says("done")],
            [shell("echo hi"), says("found")],
        );
        let mut conversation = Conversation::start(fixture.agent(model)).unwrap();
        conversation.send("go");
        let mut steps = Vec::new();
        loop {
            match conversation.next().await.unwrap() {
                Update::Progress(Event::SubagentStarted { session, .. }) => {
                    steps.push((session, "started"));
                }
                Update::SubagentProgress { session, event } => match event {
                    Event::ToolStarted { .. } => steps.push((session, "calls a tool")),
                    Event::ToolFinished(_) => steps.push((session, "has the result")),
                    Event::ContextUsed(_) => steps.push((session, "answered")),
                    _ => {}
                },
                Update::Progress(Event::SubagentFinished { session, .. }) => {
                    steps.push((session, "finished"));
                }
                Update::Stopped { .. } => break,
                _ => {}
            }
        }
        let child = steps[0].0;
        assert_ne!(child, conversation.session());
        assert_eq!(
            steps,
            [
                "started",
                "answered",
                "calls a tool",
                "has the result",
                "answered",
                "finished",
            ]
            .map(|step| (child, step))
        );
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
    async fn a_message_sent_as_a_run_ends_counts_as_work() {
        let fixture = Fixture::new();
        let mut conversation = start(&fixture, [says("one"), says("two")]);
        conversation.send("first");
        while conversation.is_working() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        conversation.send("second");
        wait_for_stop(&mut conversation).await;
        assert!(conversation.is_working());
        wait_for_stop(&mut conversation).await;
        assert!(!conversation.is_working());
    }

    #[tokio::test]
    async fn history_is_told_in_events() {
        let fixture = Fixture::new();
        let mut first = start(&fixture, [shell("echo hi"), says("done")]);
        assert!(first.history().is_empty());
        first.send("go");
        wait_for_stop(&mut first).await;
        drop(first);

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
    fn an_answer_is_unfinished_until_it_is_complete_or_started_again() {
        let text = |text: &str| Event::Delta(Delta::Text(text.into()));
        let usage = crate::agent::ContextUsage {
            tokens: 1,
            window: None,
        };
        let retry = Event::Retrying {
            problem: "connection lost".into(),
            delay: Duration::ZERO,
        };
        for (events, expected) in [
            (vec![text("one "), text("two")], "one two"),
            (vec![text("one"), Event::ContextUsed(usage)], ""),
            (vec![text("one "), retry, text("again")], "again"),
        ] {
            let mut unfinished = String::new();
            for event in &events {
                follow_answer(&mut unfinished, event);
            }
            assert_eq!(unfinished, expected);
        }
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
