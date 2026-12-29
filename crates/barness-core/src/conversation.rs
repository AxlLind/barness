use std::pin::pin;
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::agent::{Agent, AgentError, Event, Input, drain, split};
use crate::mode::{Incoming, NeedsInput, Prompt};
use crate::model::{Delta, Message, Model};
use crate::session::{Outcome, SessionError};
use crate::tools::ToolOutput;

enum Command {
    Message(Incoming, Arc<()>),
    Cancel,
    StopBackground(u64),
    Answer(Vec<String>),
    Attend(bool),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Update {
    Started {
        prompt: Option<String>,
        at: SystemTime,
    },
    Progress(Event),
    PromptWaiting(String),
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
    pub(crate) fn start<M: Model>(mut agent: Agent<M>) -> Result<Self, SessionError> {
        agent.recover()?;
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

    pub fn send(&self, prompt: impl Into<Prompt>) {
        self.receive(Incoming::Prompt(prompt.into()));
    }

    pub fn tell(&self, needs_input: NeedsInput) {
        self.receive(Incoming::NeedsInput(needs_input));
    }

    fn receive(&self, incoming: Incoming) {
        let command = Command::Message(incoming, self.unhandled.clone());
        let _ = self.commands.send(command);
    }

    pub fn cancel(&self) {
        let _ = self.commands.send(Command::Cancel);
    }

    pub fn stop_command(&self, number: u64) {
        let _ = self.commands.send(Command::StopBackground(number));
    }

    pub fn answer(&self, answers: Vec<String>) {
        let _ = self.commands.send(Command::Answer(answers));
    }

    pub fn attend(&self, is_attended: bool) {
        let _ = self.commands.send(Command::Attend(is_attended));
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
    let (events, mut reported) = unbounded_channel();
    agent.report_to(events);
    let stopper = agent.command_stopper();
    let asker = agent.asker();
    loop {
        let mut handled = Vec::new();
        let input = tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Message(incoming, unhandled)) => {
                    handled.push(unhandled);
                    Input::Incoming(incoming)
                }
                Some(Command::StopBackground(number)) => {
                    stopper.stop(number);
                    continue;
                }
                Some(Command::Attend(is_attended)) => {
                    asker.attend(is_attended);
                    continue;
                }
                Some(Command::Cancel | Command::Answer(_)) => continue,
                None => return,
            },
            Some((source, event)) = reported.recv() => {
                report(progress(source, event));
                continue;
            }
            Some(ended) = agent.next_ended_command() => {
                if ended.is_stopped {
                    let mut on_event = |event| report(Update::Progress(event));
                    match agent.receive_command(ended, &mut on_event) {
                        Ok(()) => continue,
                        Err(_) => return,
                    }
                }
                Input::CommandEnded(ended)
            }
        };
        let prompt = match &input {
            Input::Incoming(Incoming::Prompt(prompt)) => Some(prompt.text.clone()),
            Input::Incoming(Incoming::NeedsInput(_)) | Input::CommandEnded(_) => None,
        };
        report(Update::Started {
            prompt,
            at: SystemTime::now(),
        });
        let (queue, mut queued) = unbounded_channel();
        let mut unfinished_answer = String::new();
        let outcome = {
            let mut work = pin!(agent.send(
                input,
                |event| {
                    follow_answer(&mut unfinished_answer, &event);
                    report(Update::Progress(event));
                },
                &mut queued,
            ));
            loop {
                tokio::select! {
                    biased;
                    Some((source, event)) = reported.recv() => {
                        report(progress(source, event));
                    }
                    result = &mut work => break result.into(),
                    command = commands.recv() => match command {
                        Some(Command::Message(message, unhandled)) => {
                            handled.push(unhandled);
                            if let Incoming::Prompt(prompt) = &message {
                                report(Update::PromptWaiting(prompt.text.clone()));
                            }
                            let _ = queue.send(message);
                        }
                        Some(Command::StopBackground(number)) => stopper.stop(number),
                        Some(Command::Answer(answers)) => {
                            if asker.answer(answers) {
                                report(Update::Progress(Event::Answered));
                            }
                        }
                        Some(Command::Attend(is_attended)) => {
                            if asker.attend(is_attended) {
                                break Outcome::Cancelled;
                            }
                        }
                        Some(Command::Cancel) | None => break Outcome::Cancelled,
                    }
                }
            }
        };
        let stopped = agent
            .stop_work(&mut |event| report(Update::Progress(event)))
            .await;
        while let Ok((source, event)) = reported.try_recv() {
            report(progress(source, event));
        }
        let (unread, needing_input) = split(drain(&mut queued));
        let unread = unread.into_iter().map(|prompt| prompt.text).collect();
        let saved = stopped
            .and_then(|()| agent.keep_unfinished_answer(&unfinished_answer))
            .and_then(|()| {
                let mut on_event = |event| report(Update::Progress(event));
                needing_input.into_iter().try_for_each(|needs_input| {
                    agent.receive_needs_input(needs_input, &mut on_event)
                })
            })
            .and_then(|()| agent.session().finish_run(&outcome));
        let outcome = match saved {
            Ok(()) => outcome,
            Err(error) => Outcome::Failed(error.to_string()),
        };
        drop(handled);
        report(Update::Stopped { outcome, unread });
    }
}

fn progress(source: Option<i64>, event: Event) -> Update {
    match source {
        Some(session) => Update::SubagentProgress { session, event },
        None => Update::Progress(event),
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
        Message::ModeChanged { mode } => vec![Event::ModeChanged(*mode)],
        Message::SkillChosen { name, file } => vec![Event::SkillChosen {
            name: name.clone(),
            is_found: file.is_some(),
        }],
        Message::Assistant {
            content,
            tool_calls,
            ..
        } => {
            let calls = tool_calls.iter().map(|call| Event::ToolStarted {
                id: call.id.clone(),
                at: None,
                name: call.function.name.clone(),
                arguments: call.function.unvalidated_arguments.clone(),
            });
            let text = Event::Delta(Delta::Text(content.clone()));
            std::iter::once(text).chain(calls).collect()
        }
        Message::Tool {
            tool_call_id,
            content,
            ending,
            background_command,
        } => vec![Event::ToolFinished {
            id: tool_call_id.clone(),
            output: ToolOutput {
                content: content.clone(),
                ending: *ending,
            },
            background_command: *background_command,
        }],
        Message::CommandEnded {
            command,
            content,
            ending,
        } => vec![Event::CommandEnded {
            command: *command,
            output: ToolOutput {
                content: content.clone(),
                ending: *ending,
            },
        }],
        Message::SessionNeedsInput(needs_input) => {
            vec![Event::SessionNeedsInput(needs_input.clone())]
        }
        Message::Report {
            session,
            description,
            problem,
            ..
        } => vec![Event::SubagentFinished {
            session: *session,
            description: description.clone(),
            problem: problem.clone(),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tests::{
        Fixture, ScriptedModel, calls, says, shell, starts, wait_until, within_limit,
    };
    use crate::commands::Exit;
    use crate::model::Turn;
    use crate::tools::Ending;
    use std::time::Duration;

    const WAIT: &str = r#"{"command":"sleep 30","background":false}"#;

    fn start(fixture: &Fixture, turns: impl IntoIterator<Item = Turn>) -> Conversation {
        Conversation::start(fixture.agent(ScriptedModel::new(turns))).unwrap()
    }

    async fn next(conversation: &mut Conversation) -> Update {
        within_limit(conversation.next()).await.unwrap()
    }

    async fn wait_for_tool(conversation: &mut Conversation) {
        while !matches!(
            next(conversation).await,
            Update::Progress(Event::ToolStarted { .. })
        ) {}
    }

    async fn wait_for_stop(conversation: &mut Conversation) -> Update {
        loop {
            let update = next(conversation).await;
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
            next(&mut conversation).await,
            Update::Started { prompt: Some(prompt), .. } if prompt == "hello"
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
        let mut waiting = Vec::new();
        let update = loop {
            match next(&mut conversation).await {
                Update::PromptWaiting(text) => waiting.push(text),
                Update::Stopped { outcome, unread } => break Update::Stopped { outcome, unread },
                _ => {}
            }
        };
        assert_eq!(waiting, ["first", "second"]);
        assert_eq!(update, stopped(Outcome::Cancelled, &["first", "second"]));
        assert!(!conversation.is_working());

        conversation.send("again");
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Finished, &[]));
    }

    #[tokio::test]
    async fn cancelling_keeps_the_news_that_a_session_needs_input() {
        let fixture = Fixture::new();
        let mut conversation = start(&fixture, [calls("shell", WAIT)]);
        conversation.send("wait");
        wait_for_tool(&mut conversation).await;
        let needs_input = NeedsInput {
            session: 9,
            project: "/p".into(),
            outcome: Outcome::Finished,
        };
        conversation.tell(needs_input.clone());
        conversation.cancel();
        let expected = Event::SessionNeedsInput(needs_input);
        while next(&mut conversation).await != Update::Progress(expected.clone()) {}
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &[]));
        drop(conversation);
        assert_eq!(start(&fixture, []).history().last(), Some(&expected));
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
        wait_until(|| started.exists()).await;
        conversation.send("how is it going?");
        let expected = Update::Progress(Event::UserMessage("how is it going?".into()));
        while next(&mut conversation).await != expected {}
        conversation.cancel();
        let mut reported = None;
        loop {
            match next(&mut conversation).await {
                Update::Progress(event @ Event::SubagentFinished { .. }) => reported = Some(event),
                Update::Stopped { .. } => break,
                _ => {}
            }
        }
        let reported = reported.unwrap();
        assert!(
            matches!(&reported, Event::SubagentFinished { description, problem: Some(problem), .. }
                if description == "look" && problem.contains("stopped before"))
        );
        let reopened = Conversation::start(fixture.agent(ScriptedModel::new([]))).unwrap();
        assert!(reopened.history().contains(&reported));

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
            match next(&mut conversation).await {
                Update::Progress(Event::SubagentStarted { session, .. }) => {
                    steps.push((session, "started"));
                }
                Update::SubagentProgress { session, event } => match event {
                    Event::ToolStarted { .. } => steps.push((session, "calls a tool")),
                    Event::ToolFinished { .. } => steps.push((session, "has the result")),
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

    async fn wait_for_output(conversation: &mut Conversation, expected: &str) -> Update {
        loop {
            let update = next(conversation).await;
            if let Update::Progress(Event::OutputChanged { last_lines, .. })
            | Update::SubagentProgress {
                event: Event::OutputChanged { last_lines, .. },
                ..
            } = &update
                && last_lines == &[expected]
            {
                return update;
            }
        }
    }

    #[tokio::test]
    async fn output_is_told_while_a_command_runs_and_the_agent_is_idle() {
        let fixture = Fixture::new();
        let wait = "until test -e go; do sleep 0.01; done";
        let turns = [
            shell("echo working; sleep 0.5"),
            background(&format!("{wait}; echo ready; sleep 60")),
            says("started"),
        ];
        let mut conversation = start(&fixture, turns);
        conversation.send("go");
        wait_for_output(&mut conversation, "working").await;
        wait_for_stop(&mut conversation).await;
        std::fs::write(fixture.project().join("go"), "").unwrap();
        let update = wait_for_output(&mut conversation, "ready").await;
        assert!(matches!(update, Update::Progress(_)));
        assert!(!conversation.is_working());
    }

    #[tokio::test]
    async fn output_of_a_subagent_is_told_as_its_own() {
        let fixture = Fixture::new();
        let model = ScriptedModel::with_subagents(
            [starts("general"), says("waiting"), says("done")],
            [shell("echo hi; sleep 0.5"), says("found")],
        );
        let mut conversation = Conversation::start(fixture.agent(model)).unwrap();
        conversation.send("go");
        let update = wait_for_output(&mut conversation, "hi").await;
        assert!(matches!(update, Update::SubagentProgress { .. }));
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

    fn background(command: &str) -> Turn {
        calls(
            "shell",
            &format!(r#"{{"command":"{command}","background":true}}"#),
        )
    }

    async fn wait_for_command(conversation: &mut Conversation) -> String {
        loop {
            if let Update::Progress(Event::CommandEnded { output, .. }) = next(conversation).await {
                return output.content;
            }
        }
    }

    #[tokio::test]
    async fn the_end_of_a_background_command_wakes_an_idle_agent() {
        let fixture = Fixture::new();
        let turns = [
            background("sleep 1; echo found"),
            says("started"),
            says("seen"),
        ];
        let mut conversation = start(&fixture, turns);
        conversation.send("go");
        wait_for_stop(&mut conversation).await;
        assert!(!conversation.is_working());
        wait_for_output(&mut conversation, "found").await;
        assert!(matches!(
            next(&mut conversation).await,
            Update::Started { prompt: None, .. }
        ));
        let output = wait_for_command(&mut conversation).await;
        assert_eq!(output, "found\n[exit code 0]");
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Finished, &[]));
    }

    #[tokio::test]
    async fn cancelling_keeps_background_commands_until_each_is_stopped() {
        let fixture = Fixture::new();
        let file = fixture.project().join("ticks");
        let ticking = background("while sleep 0.1; do echo >> ticks; done");
        let turns = [ticking, background("sleep 60"), calls("shell", WAIT)];
        let mut conversation = start(&fixture, turns);
        conversation.send("go");
        for _ in 0..3 {
            wait_for_tool(&mut conversation).await;
        }
        conversation.cancel();
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &[]));
        let ticks = || std::fs::read(&file).map_or(0, |text| text.len());
        let before = ticks();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(ticks() > before);

        conversation.stop_command(1);
        let mut still_running = Vec::new();
        let (stopped, output) = loop {
            match next(&mut conversation).await {
                Update::Progress(Event::CommandsRunning(commands)) => {
                    still_running = commands.iter().map(|command| command.number).collect();
                }
                Update::Progress(Event::CommandEnded { command, output }) => {
                    break (command, output.content);
                }
                _ => {}
            }
        };
        assert_eq!((stopped, output.as_str()), (1, "[stopped on request]"));
        assert_eq!(still_running, [2]);
        let before = ticks();
        let woken = tokio::time::timeout(Duration::from_secs(1), conversation.next());
        assert!(woken.await.is_err());
        assert_eq!(ticks(), before);
    }

    #[tokio::test]
    async fn results_are_told_the_same_when_the_session_is_opened_again() {
        let fixture = Fixture::new();
        let turns = [
            shell("exit 3"),
            background("exit 4"),
            says("ok"),
            shell("sleep 60"),
        ];
        let mut conversation = start(&fixture, turns);
        let result_of = |event: &Event| match event {
            Event::ToolFinished { output, .. } | Event::CommandEnded { output, .. } => {
                Some((output.content.clone(), output.ending))
            }
            _ => None,
        };
        let mut told = Vec::new();
        conversation.send("go");
        loop {
            match next(&mut conversation).await {
                Update::Progress(Event::ToolStarted { arguments, .. })
                    if arguments.contains("sleep 60") =>
                {
                    conversation.cancel();
                }
                Update::Progress(event) => told.extend(result_of(&event)),
                Update::Stopped {
                    outcome: Outcome::Cancelled,
                    ..
                } => break,
                _ => {}
            }
        }
        assert_eq!(
            told[0],
            ("[exit code 3]".into(), Ending::Exited(Exit::Code(3)))
        );
        assert!(told.contains(&("[exit code 4]".into(), Ending::Exited(Exit::Code(4)))));
        assert!(told.last().unwrap().0.contains("interrupted"));
        drop(conversation);

        let again = start(&fixture, []);
        let history: Vec<_> = again.history().iter().filter_map(result_of).collect();
        assert_eq!(history, told);
    }

    #[tokio::test]
    async fn the_exit_of_a_background_command_is_told_while_other_tools_run() {
        let fixture = Fixture::new();
        let mut both = background("exit 3");
        both.tool_calls.extend(calls("shell", WAIT).tool_calls);
        let mut conversation = start(&fixture, [both, says("seen"), says("done")]);
        conversation.send("go");
        loop {
            if let Update::Progress(Event::CommandsRunning(commands)) =
                next(&mut conversation).await
                && let Some(ending) = commands[0].ending
            {
                assert_eq!(ending, Ending::Exited(Exit::Code(3)));
                break;
            }
        }
        conversation.cancel();
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &[]));
        assert_eq!(wait_for_command(&mut conversation).await, "[exit code 3]");
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Finished, &[]));
    }

    #[tokio::test]
    async fn commands_lost_with_the_server_are_reported_once() {
        let fixture = Fixture::new();
        let mut conversation = start(&fixture, [background("sleep 60"), says("started")]);
        conversation.send("go");
        wait_for_stop(&mut conversation).await;
        drop(conversation);
        tokio::time::sleep(Duration::from_millis(200)).await;
        for _ in 0..2 {
            let resumed = start(&fixture, []);
            let lost = resumed.history().iter().filter(|event| {
                matches!(event, Event::CommandEnded { command: 1, output }
                    if output.content.contains("server stopped"))
            });
            assert_eq!(lost.count(), 1);
        }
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
        wait_until(|| !conversation.is_working()).await;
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
            [prompt, nothing, Event::ToolStarted { .. }, Event::ToolFinished { output, .. }, answer]
                if *prompt == Event::UserMessage("go".into())
                    && *nothing == text("")
                    && output.content.starts_with("hi")
                    && *answer == text("done")
        ));
    }

    const ASK: &str = r#"{"questions":[{"question":"Which one?","options":[{"label":"A","description":"the first"}]}]}"#;

    async fn wait_for_question(conversation: &mut Conversation) -> Vec<crate::Question> {
        loop {
            if let Update::Progress(Event::Asked(questions)) = next(conversation).await {
                return questions;
            }
        }
    }

    async fn tool_output(conversation: &mut Conversation) -> ToolOutput {
        loop {
            if let Update::Progress(Event::ToolFinished { output, .. }) = next(conversation).await {
                return output;
            }
        }
    }

    #[tokio::test]
    async fn only_an_attended_session_asks_and_waits_for_the_answer() {
        let fixture = Fixture::new();
        let turns = [
            calls("question", ASK),
            says("asked in text"),
            calls("question", ASK),
            says("ok"),
        ];
        let mut conversation = start(&fixture, turns);
        conversation.send("go");
        let output = tool_output(&mut conversation).await;
        assert!(
            output.content.contains("ask in your answer instead"),
            "{output:?}"
        );
        wait_for_stop(&mut conversation).await;

        conversation.attend(true);
        conversation.send("again");
        let questions = wait_for_question(&mut conversation).await;
        assert_eq!(questions[0].question, "Which one?");
        conversation.answer(vec!["A".into()]);
        assert_eq!(
            next(&mut conversation).await,
            Update::Progress(Event::Answered)
        );
        let output = tool_output(&mut conversation).await;
        assert_eq!(output.content, "Which one?\n→ A");
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Finished, &[]));
    }

    #[tokio::test]
    async fn leaving_an_open_question_stops_the_run() {
        let fixture = Fixture::new();
        let mut conversation = start(&fixture, [calls("question", ASK), says("unused")]);
        conversation.attend(true);
        conversation.send("go");
        wait_for_question(&mut conversation).await;
        conversation.attend(false);
        let update = wait_for_stop(&mut conversation).await;
        assert_eq!(update, stopped(Outcome::Cancelled, &[]));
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
            description: "look".into(),
            content: "Task: look\n\nfound".into(),
            problem: Some("cut off".into()),
        };
        let expected = Event::SubagentFinished {
            session: 7,
            description: "look".into(),
            problem: Some("cut off".into()),
        };
        assert_eq!(events_of(&report), [expected]);
        assert_eq!(events_of(&Message::system("hidden")), []);
    }
}
