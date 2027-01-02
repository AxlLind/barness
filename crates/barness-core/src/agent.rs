use std::io;
use std::pin::pin;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use crate::commands::{BackgroundCommand, CommandStopper, Commands, Exit, RunningCommand};
use crate::compaction;
use crate::mode::{Incoming, Mode, NeedsInput, Prompt};
use crate::model::{Delta, Message, Model, ModelError, Request, ToolCall, ToolSpec, Turn};
use crate::session::{Session, SessionError};
use crate::skills::SkillFinder;
use crate::subagent::{Finished, STOPPED, Subagents};
use crate::tools::question::{self, Asker, Question};
use crate::tools::shell::{command_result, still_running, wait_in_foreground};
use crate::tools::subagent::Kind;
use crate::tools::{
    self, Call, Ending, Started, ToolOutput, Tools, failure, stop_command, subagent, success,
};

const ASSUMED_WINDOW: u32 = 128_000;
const MIN_BYTES_PER_TOKEN: usize = 3;
const MAX_OUTPUT_WINDOW_PERCENT: usize = 10;
const MAX_OUTPUTS_WINDOW_PERCENT: usize = 20;
const MIN_OUTPUT_BYTES: usize = 1_000;
const SUMMARIZE_AT_WINDOW_PERCENT: usize = 80;
const KEPT_WINDOW_PERCENT: usize = 20;
const SUMMARY_INPUT_WINDOW_PERCENTS: [usize; 3] = [60, 30, 15];
const SUMMARY_WINDOW_PERCENT: usize = 10;
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
const MAX_EMPTY_ANSWERS: usize = 3;
const EMPTY_ANSWER: &str = "Your last answer was empty. Continue with the work, \
                            or if it is done, answer with the result.";
const CUT_OFF: &str = "length";
const MAX_CUT_OFF_ANSWERS: usize = 3;
const CONTINUE_CUT_OFF: &str = "Your last answer was cut off by the output limit. \
                                Continue exactly where it stopped, without repeating anything.";
const INTERRUPTED: &str = "interrupted before this tool finished; its effects are unknown";
const UNFINISHED_ANSWER: &str = "[interrupted before this answer was finished]";
const LOST: &str = "[killed, because the barness server stopped while it was running]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    pub tokens: u32,
    pub window: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    Delta(Delta),
    ContextUsed(ContextUsage),
    UserMessage(String),
    ModeChanged(Mode),
    ModelChanged(String),
    SkillChosen {
        name: String,
        is_found: bool,
    },
    EmptyAnswer,
    CutOff,
    Summarizing,
    Summarized(String),
    Retrying {
        problem: String,
        delay: Duration,
    },
    ToolStarted {
        id: String,
        name: String,
        arguments: String,
        at: Option<SystemTime>,
    },
    OutputChanged {
        id: String,
        command: u64,
        end: String,
    },
    ToolFinished {
        id: String,
        output: ToolOutput,
        background_command: Option<u64>,
    },
    CommandsRunning(Vec<BackgroundCommand>),
    CommandEnded {
        command: u64,
        output: ToolOutput,
    },
    SubagentStarted {
        session: i64,
        description: String,
        prompt: String,
    },
    SubagentFinished {
        session: i64,
        description: String,
        problem: Option<String>,
    },
    SessionNeedsInput(NeedsInput),
    Asked(Vec<Question>),
    Answered,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("the context is full and the model did not write a usable summary")]
    NoSummary,
    #[error("the answer was cut off by the output limit {MAX_CUT_OFF_ANSWERS} times in a row")]
    CutOff,
    #[error("the model gave an empty answer {MAX_EMPTY_ANSWERS} times in a row")]
    NoAnswer,
}

pub struct EndedCommand {
    number: u64,
    output: ToolOutput,
}

impl EndedCommand {
    pub fn is_stopped(&self) -> bool {
        self.output.ending == Ending::Exited(Exit::Stopped)
    }
}

pub enum Input {
    Incoming(Incoming),
    CommandEnded(EndedCommand),
}

impl From<Prompt> for Input {
    fn from(prompt: Prompt) -> Self {
        Self::Incoming(Incoming::Prompt(prompt))
    }
}

#[cfg(test)]
impl From<&str> for Input {
    fn from(message: &str) -> Self {
        Self::Incoming(Incoming::Prompt(message.into()))
    }
}

enum Step {
    Done(ToolOutput, Option<u64>),
    Foreground(RunningCommand),
    Asked(Vec<Question>, oneshot::Receiver<Vec<String>>),
}

#[derive(Debug, Clone)]
pub struct Window {
    model: String,
    tokens: Option<u32>,
}

pub struct Agent<M> {
    model: M,
    model_name: String,
    tools: Tools,
    session: Session,
    skills: SkillFinder,
    system_prompt: String,
    project_instructions: Option<String>,
    is_subagent: bool,
    subagents: Subagents,
    commands: Commands,
    events: Option<UnboundedSender<(Option<i64>, Event)>>,
    asker: Asker,
    window: Option<Window>,
}

impl<M: Model> Agent<M> {
    pub fn new(
        model: M,
        default_model: String,
        tools: Tools,
        session: Session,
        skills: SkillFinder,
        system_prompt: String,
        project_instructions: Option<String>,
    ) -> Self {
        Self {
            model,
            model_name: session.model().map_or(default_model, str::to_owned),
            tools,
            session,
            skills,
            system_prompt,
            project_instructions,
            is_subagent: false,
            subagents: Subagents::default(),
            commands: Commands::default(),
            events: None,
            asker: Asker::default(),
            window: None,
        }
    }

    pub fn report_to(&mut self, events: UnboundedSender<(Option<i64>, Event)>) {
        self.events = Some(events);
    }

    pub fn asker(&self) -> Asker {
        self.asker.clone()
    }

    pub fn model_name(&self) -> &str {
        &self.model_name
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub async fn send(
        &mut self,
        input: impl Into<Input>,
        mut on_event: impl FnMut(Event) + Send,
        inbox: &mut UnboundedReceiver<Incoming>,
    ) -> Result<(), AgentError> {
        self.session.start_run()?;
        self.prepare_history()?;
        match input.into() {
            Input::Incoming(Incoming::Prompt(Prompt {
                text,
                mode,
                model,
                skill,
            })) => {
                self.enter(mode, &mut on_event)?;
                self.use_model(model, &mut on_event)?;
                self.choose(skill, &mut on_event)?;
                self.session.append(Message::user(text))?;
            }
            Input::Incoming(Incoming::NeedsInput(needs_input)) => {
                self.record(Message::SessionNeedsInput(needs_input), &mut on_event)?;
            }
            Input::CommandEnded(ended) => self.receive_command(ended, &mut on_event)?,
        }

        let mut is_finished = false;
        let mut empty_answers = 0;
        let mut cut_off_answers = 0;
        loop {
            while let Some(finished) = self.subagents.try_next() {
                self.receive_report(finished, &mut on_event)?;
                is_finished = false;
            }
            while self.commands.has_ended() {
                if let Some(ended) = self.next_ended_command().await {
                    is_finished &= ended.is_stopped();
                    self.receive_command(ended, &mut on_event)?;
                }
            }
            let waiting = drain(inbox);
            is_finished &= waiting.is_empty();
            self.receive(waiting, &mut on_event)?;
            let has_subagents = self.subagents.count() > 0;
            let has_commands = self.commands.count() > 0;
            let must_wait = has_subagents || (self.is_subagent && has_commands);
            if is_finished && !must_wait {
                return Ok(());
            }
            if is_finished {
                tokio::select! {
                    Some(finished) = self.subagents.next() => {
                        self.receive_report(finished, &mut on_event)?;
                    }
                    Some((command, exit)) = self.commands.next() => {
                        self.receive_command(ended(&command, &exit), &mut on_event)?;
                    }
                    Some(incoming) = inbox.recv() => self.receive(vec![incoming], &mut on_event)?,
                }
                is_finished = false;
                continue;
            }
            self.measure_window(&mut on_event).await?;
            let used = self.estimated_tokens();
            on_event(self.context_used(used));
            if self.summarize_if_full(used, &mut on_event).await? {
                on_event(self.context_used(self.estimated_tokens()));
            }
            let mut messages = self.session.context();
            if empty_answers > 0 {
                messages.push(Message::user(EMPTY_ANSWER));
            }
            if cut_off_answers > 0 {
                messages.push(Message::user(CONTINUE_CUT_OFF));
            }
            let request = Request {
                model: self.model_name.clone(),
                messages,
                tools: self.tool_specs(),
            };
            let mut turn = self.respond_to(&request, &mut on_event).await?;
            make_ids_unique(&mut turn.tool_calls);

            let used = turn.context_tokens.unwrap_or(used);
            on_event(self.context_used(used));

            let is_cut_off = turn.finish_reason == CUT_OFF && turn.tool_calls.is_empty();
            if is_cut_off && self.summarize_if_full(used, &mut on_event).await? {
                continue;
            }
            let is_empty = turn.text.trim().is_empty() && turn.tool_calls.is_empty();
            if is_empty && !is_cut_off && !has_subagents && !has_commands {
                empty_answers += 1;
                if empty_answers == MAX_EMPTY_ANSWERS {
                    return Err(AgentError::NoAnswer);
                }
                on_event(Event::EmptyAnswer);
                continue;
            }
            empty_answers = 0;
            self.session.append(turn.to_message())?;
            if is_cut_off {
                cut_off_answers += 1;
                if cut_off_answers == MAX_CUT_OFF_ANSWERS {
                    return Err(AgentError::CutOff);
                }
                on_event(Event::CutOff);
                continue;
            }
            cut_off_answers = 0;
            is_finished = turn.tool_calls.is_empty();
            let max_output_bytes = self.max_output_bytes(turn.tool_calls.len());
            for call in &turn.tool_calls {
                on_event(Event::ToolStarted {
                    id: call.id.clone(),
                    name: call.function.name.clone(),
                    arguments: call.function.unvalidated_arguments.clone(),
                    at: Some(SystemTime::now()),
                });
            }
            let mut running = FuturesUnordered::new();
            let tools = self.allowed_tools();
            for call in &turn.tool_calls {
                let parsed = Call::parse(&call.function, tools.access(), self.is_subagent);
                let step = match parsed {
                    Ok(Call::Sandbox(sandbox_call)) => {
                        let started = tools.start(sandbox_call, max_output_bytes);
                        self.step(&call.id, started, &mut on_event)
                    }
                    Ok(Call::StopCommand(arguments)) => {
                        Step::Done(self.stop_command(&arguments), None)
                    }
                    Ok(Call::Subagent(arguments)) => {
                        let result = self.start_subagent(arguments, &mut on_event);
                        Step::Done(result.map_or_else(failure, success), None)
                    }
                    Ok(Call::Question(arguments)) => match self.asker.ask(&arguments.questions) {
                        Ok(answered) => {
                            on_event(Event::Asked(arguments.questions.clone()));
                            Step::Asked(arguments.questions, answered)
                        }
                        Err(error) => Step::Done(failure(error), None),
                    },
                    Err(error) => Step::Done(failure(error), None),
                };
                running.push(async move {
                    match step {
                        Step::Done(output, background) => (call, output, background, None),
                        Step::Foreground(command) => {
                            let (output, command) = wait_in_foreground(command).await;
                            let background = command.as_ref().map(|command| command.number);
                            (call, output, background, command)
                        }
                        Step::Asked(questions, answered) => {
                            let output = match answered.await {
                                Ok(answers) => success(question::answered(&questions, &answers)),
                                Err(_) => failure("the question was closed without an answer"),
                            };
                            (call, output, None, None)
                        }
                    }
                });
            }
            loop {
                let (call, output, background_command, command) = tokio::select! {
                    biased;
                    finished = running.next() => match finished {
                        Some(finished) => finished,
                        None => break,
                    },
                    () = self.commands.next_exit() => {
                        on_event(self.commands_running());
                        continue;
                    }
                };
                if let Some(command) = command {
                    self.keep_running(command, true, &mut on_event);
                }
                let result = Message::tool_result(call, output, background_command);
                self.record(result, &mut on_event)?;
            }
        }
    }

    async fn measure_window(
        &mut self,
        on_event: &mut (impl FnMut(Event) + Send),
    ) -> Result<(), ModelError> {
        if let Some(window) = &self.window
            && window.model == self.model_name
        {
            return Ok(());
        }
        let mut backoff = Backoff::default();
        let tokens = loop {
            match self.model.context_window(&self.model_name).await {
                Ok(tokens) => break tokens,
                Err(error) => backoff.wait(error, on_event).await?,
            }
        };
        self.window = Some(Window {
            model: self.model_name.clone(),
            tokens,
        });
        Ok(())
    }

    async fn respond_to(
        &mut self,
        request: &Request,
        on_event: &mut (impl FnMut(Event) + Send),
    ) -> Result<Turn, ModelError> {
        let on_event = Mutex::new(on_event);
        let tell = |event| (on_event.lock().unwrap_or_else(PoisonError::into_inner))(event);
        let mut tell_progress = tell;
        let mut responding = pin!(respond(
            &self.model,
            request,
            &mut tell_progress,
            |tell, delta| tell(Event::Delta(delta)),
        ));
        loop {
            tokio::select! {
                biased;
                turn = &mut responding => return turn,
                () = self.commands.next_exit() => {
                    tell(Event::CommandsRunning(self.commands.listed()));
                }
            }
        }
    }

    fn step(&mut self, id: &str, started: Started, on_event: &mut impl FnMut(Event)) -> Step {
        match started {
            Started::Done(output) => Step::Done(output, None),
            Started::Foreground(mut command) => {
                self.report_output(id, &mut command);
                Step::Foreground(command)
            }
            Started::Background(mut command) => {
                self.report_output(id, &mut command);
                let output = still_running(&command);
                let number = Some(command.number);
                self.keep_running(command, false, on_event);
                Step::Done(output, number)
            }
        }
    }

    fn report_output(&self, id: &str, command: &mut RunningCommand) {
        let Some(events) = self.events.clone() else {
            return;
        };
        let source = self.source();
        let id = id.to_owned();
        let number = command.number;
        command.report_output(move |end| {
            let event = Event::OutputChanged {
                id: id.clone(),
                command: number,
                end,
            };
            let _ = events.send((source, event));
        });
    }

    fn source(&self) -> Option<i64> {
        self.is_subagent.then(|| self.session.id())
    }

    pub fn keep_unfinished_answer(&mut self, text: &str) -> Result<(), SessionError> {
        if text.trim().is_empty() {
            return Ok(());
        }
        self.session.append(Message::Assistant {
            content: format!("{}\n\n{UNFINISHED_ANSWER}", text.trim_end()),
            reasoning: None,
            tool_calls: Vec::new(),
            context_tokens: None,
        })
    }

    pub async fn stop_work(
        &mut self,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), SessionError> {
        let stopped = self.subagents.stop().await;
        self.answer_interrupted_calls(on_event)?;
        for finished in stopped {
            self.receive_report(finished, on_event)?;
        }
        Ok(())
    }

    pub fn recover(&mut self) -> Result<(), SessionError> {
        self.answer_interrupted_calls(&mut |_| {})?;
        for (session, description) in self.session.unreported_children()? {
            let lost = Finished {
                session,
                description,
                result: Err(STOPPED.into()),
            };
            self.receive_report(lost, &mut |_| {})?;
        }
        for command in self.session.unended_commands() {
            self.session.append(Message::CommandEnded {
                command,
                content: LOST.into(),
                ending: Ending::Failed,
                took: None,
            })?;
        }
        Ok(())
    }

    pub fn command_stopper(&self) -> CommandStopper {
        self.commands.stopper()
    }

    pub async fn next_ended_command(&mut self) -> Option<EndedCommand> {
        let (command, exit) = self.commands.next().await?;
        Some(ended(&command, &exit))
    }

    fn keep_running(
        &mut self,
        mut command: RunningCommand,
        is_awaited: bool,
        on_event: &mut impl FnMut(Event),
    ) {
        command.is_awaited = is_awaited;
        self.commands.add(command);
        on_event(self.commands_running());
    }

    fn commands_running(&self) -> Event {
        Event::CommandsRunning(self.commands.listed())
    }

    fn stop_command(&self, arguments: &stop_command::Arguments) -> ToolOutput {
        let number = arguments.command;
        if self.commands.stop(number) {
            success(format!("stopping background command {number}"))
        } else {
            failure(format!("background command {number} is not running"))
        }
    }

    pub fn receive_command(
        &mut self,
        ended: EndedCommand,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), SessionError> {
        let EndedCommand { number, output } = ended;
        let running = self.commands_running();
        let ended = Message::CommandEnded {
            command: number,
            content: output.content,
            ending: output.ending,
            took: output.took,
        };
        self.record(ended, &mut |event| {
            on_event(running.clone());
            on_event(event);
        })
    }

    fn answer_interrupted_calls(
        &mut self,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), SessionError> {
        for call in self.session.unanswered_tool_calls() {
            let result = Message::tool_result(&call, failure(INTERRUPTED), None);
            self.record(result, on_event)?;
        }
        Ok(())
    }

    async fn complete(mut self, prompt: String) -> Result<String, String> {
        let source = self.source();
        let events = self.events.clone();
        let on_event = |event| {
            if let Some(events) = &events {
                let _ = events.send((source, event));
            }
        };
        let (_, mut no_messages) = unbounded_channel();
        let prompt = Prompt {
            text: prompt,
            mode: Mode::Build,
            model: self.model_name.clone(),
            skill: None,
        };
        let stop = self.send(prompt, on_event, &mut no_messages).await;
        let answer = match self.session.messages().last() {
            Some(Message::Assistant { content, .. }) => content.trim(),
            _ => "",
        };
        match stop {
            Ok(()) => Ok(answer.into()),
            Err(AgentError::CutOff) => Err(format!("its answer was cut off: {answer}")),
            Err(error) => Err(error.to_string()),
        }
    }

    fn start_subagent(
        &mut self,
        arguments: subagent::Arguments,
        on_event: &mut impl FnMut(Event),
    ) -> Result<String, SessionError> {
        let subagent::Arguments {
            kind,
            description,
            prompt,
        } = arguments;
        let kind = match self.session.mode() {
            Mode::Plan => Kind::Explore,
            Mode::Build => kind,
        };
        let session = self
            .session
            .create_child(self.tools.project(), &description)?;
        let id = session.id();
        let tools = match kind {
            Kind::Explore => self.tools.read_only(),
            Kind::General => self.tools.clone(),
        };
        let mut child = Self::new(
            self.model.clone(),
            self.model_name.clone(),
            tools,
            session,
            self.skills.clone(),
            format!("{}\n\n{}\n", self.system_prompt, kind.instructions()),
            self.project_instructions.clone(),
        );
        child.is_subagent = true;
        child.events = self.events.clone();
        child.window = self.window.clone();
        on_event(Event::SubagentStarted {
            session: id,
            description: description.clone(),
            prompt: prompt.clone(),
        });
        let work = child.complete(prompt);
        self.subagents.start(id, description, work);
        Ok(format!(
            "started subagent {id}; its report will arrive as a message"
        ))
    }

    fn allowed_tools(&self) -> Tools {
        match self.session.mode() {
            Mode::Plan => self.tools.read_only(),
            Mode::Build => self.tools.clone(),
        }
    }

    fn enter(&mut self, mode: Mode, on_event: &mut impl FnMut(Event)) -> Result<(), SessionError> {
        if mode != self.session.mode() {
            self.record(Message::ModeChanged { mode }, on_event)?;
        }
        Ok(())
    }

    fn use_model(
        &mut self,
        model: String,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), SessionError> {
        if self.session.model() != Some(&model) {
            let model = model.clone();
            self.record(Message::ModelChanged { model }, on_event)?;
        }
        self.model_name = model;
        Ok(())
    }

    fn choose(
        &mut self,
        skill: Option<String>,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), SessionError> {
        let Some(name) = skill else {
            return Ok(());
        };
        let found = self.skills.find().skills;
        let file = found
            .into_iter()
            .find(|skill| skill.name == name)
            .map(|skill| skill.file.display().to_string());
        self.record(Message::SkillChosen { name, file }, on_event)
    }

    fn tool_specs(&self) -> Vec<ToolSpec> {
        tools::specs(self.tools.access(), self.is_subagent)
    }

    fn receive(
        &mut self,
        incoming: Vec<Incoming>,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), SessionError> {
        let (prompts, needing_input) = split(incoming);
        for needs_input in needing_input {
            self.record(Message::SessionNeedsInput(needs_input), on_event)?;
        }
        let Some(last) = prompts.last() else {
            return Ok(());
        };
        self.enter(last.mode, on_event)?;
        self.use_model(last.model.clone(), on_event)?;
        for prompt in &prompts {
            self.choose(prompt.skill.clone(), on_event)?;
        }
        let texts: Vec<String> = prompts.into_iter().map(|prompt| prompt.text).collect();
        self.record(Message::user(texts.join("\n\n")), on_event)
    }

    pub fn record(
        &mut self,
        message: Message,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), SessionError> {
        let events = events_of(&message);
        self.session.append(message)?;
        events.into_iter().for_each(on_event);
        Ok(())
    }

    fn receive_report(
        &mut self,
        finished: Finished,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), SessionError> {
        let Finished {
            session,
            description,
            result,
        } = finished;
        let outcome = match &result {
            Ok(answer) => answer.clone(),
            Err(problem) => format!("The subagent failed: {problem}"),
        };
        let content = compaction::shorten(&outcome, self.max_output_bytes(1));
        let report = Message::Report {
            session,
            content: format!("Task: {description}\n\n{content}"),
            description,
            problem: result.err(),
        };
        self.record(report, on_event)
    }

    async fn summarize_if_full(
        &mut self,
        used_tokens: u32,
        on_event: &mut (impl FnMut(Event) + Send),
    ) -> Result<bool, AgentError> {
        let Some(window) = self.window_tokens().map(|tokens| tokens as usize) else {
            return Ok(false);
        };
        if used_tokens as usize * 100 < window * SUMMARIZE_AT_WINDOW_PERCENT {
            return Ok(false);
        }
        let bytes = |percent| window * MIN_BYTES_PER_TOKEN * percent / 100;
        let messages = self.session.messages();
        let start = self.session.first_unsummarized();
        let Some(first_kept) = [bytes(KEPT_WINDOW_PERCENT), 0]
            .into_iter()
            .map(|budget| compaction::first_kept(messages, start, budget))
            .find(|&first_kept| compaction::has_content(&messages[start..first_kept]))
        else {
            return Ok(false);
        };

        on_event(Event::Summarizing);
        let mut replaced = self.session.context();
        replaced.truncate(replaced.len() - (messages.len() - first_kept));
        let mut failure = AgentError::NoSummary;
        for percent in SUMMARY_INPUT_WINDOW_PERCENTS {
            let request = Request {
                model: self.model_name.clone(),
                messages: compaction::summary_request(&replaced, bytes(percent)),
                tools: Vec::new(),
            };
            let turn = match respond(&self.model, &request, on_event, |_, _| {}).await {
                Ok(turn) => turn,
                Err(rejection @ ModelError::Status { .. }) => {
                    failure = rejection.into();
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let summary = compaction::shorten(turn.text.trim(), bytes(SUMMARY_WINDOW_PERCENT));
            if summary.is_empty() || turn.finish_reason == CUT_OFF {
                continue;
            }
            self.session.summarize(summary.clone(), first_kept)?;
            on_event(Event::Summarized(summary));
            return Ok(true);
        }
        Err(failure)
    }

    pub fn find_window(&self) -> impl Future<Output = Option<Window>> + use<M> {
        let client = self.model.clone();
        let model = self.model_name.clone();
        async move {
            let tokens = client.context_window(&model).await.ok()?;
            Some(Window { model, tokens })
        }
    }

    pub fn opened(&mut self, window: Option<Window>) -> Event {
        if let Some(window) = window
            && window.model == self.model_name
        {
            self.window = Some(window);
        }
        self.context_used(self.estimated_tokens())
    }

    fn window_tokens(&self) -> Option<u32> {
        self.window.as_ref()?.tokens
    }

    fn context_used(&self, tokens: u32) -> Event {
        Event::ContextUsed(ContextUsage {
            tokens,
            window: self.window_tokens(),
        })
    }

    fn estimated_tokens(&self) -> u32 {
        let estimate = |messages: &[Message]| {
            let bytes: usize = messages.iter().map(compaction::size).sum();
            (bytes / MIN_BYTES_PER_TOKEN) as u32
        };
        match self.session.counted_tokens() {
            Some((tokens, later)) => tokens + estimate(later),
            None => estimate(&self.session.context()),
        }
    }

    fn max_output_bytes(&self, calls: usize) -> usize {
        let window = self.window_tokens().unwrap_or(ASSUMED_WINDOW) as usize;
        let percent = MAX_OUTPUT_WINDOW_PERCENT.min(MAX_OUTPUTS_WINDOW_PERCENT / calls.max(1));
        (window * MIN_BYTES_PER_TOKEN * percent / 100).max(MIN_OUTPUT_BYTES)
    }

    fn prepare_history(&mut self) -> Result<(), SessionError> {
        if self.session.messages().is_empty() {
            let project = self.tools.project().display().to_string();
            let mut prompt = self.system_prompt.replace("{project}", &project);
            if let Some(instructions) = &self.project_instructions {
                prompt.push_str(&format!(
                    "\n\n<project_instructions>\nThese are the project's own rules, from its AGENTS.md. \
                     Follow them.\n\n{instructions}\n</project_instructions>\n"
                ));
            }
            if let Some(catalog) = self.skills.find().catalog() {
                prompt.push_str(&format!("\n\n{catalog}\n"));
            }
            self.session.append(Message::system(prompt))?;
        }
        self.answer_interrupted_calls(&mut |_| {})?;
        Ok(())
    }
}

pub(crate) fn events_of(message: &Message) -> Vec<Event> {
    match message {
        Message::System { .. } => Vec::new(),
        Message::User { content } => vec![Event::UserMessage(content.clone())],
        Message::ModeChanged { mode } => vec![Event::ModeChanged(*mode)],
        Message::ModelChanged { model } => vec![Event::ModelChanged(model.clone())],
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
            took,
            background_command,
        } => vec![Event::ToolFinished {
            id: tool_call_id.clone(),
            output: ToolOutput {
                content: content.clone(),
                ending: *ending,
                took: *took,
            },
            background_command: *background_command,
        }],
        Message::CommandEnded {
            command,
            content,
            ending,
            took,
        } => vec![Event::CommandEnded {
            command: *command,
            output: ToolOutput {
                content: content.clone(),
                ending: *ending,
                took: *took,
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

fn ended(command: &RunningCommand, exit: &io::Result<Exit>) -> EndedCommand {
    EndedCommand {
        number: command.number,
        output: command_result(command, exit),
    }
}

pub(crate) fn drain(inbox: &mut UnboundedReceiver<Incoming>) -> Vec<Incoming> {
    std::iter::from_fn(|| inbox.try_recv().ok()).collect()
}

pub(crate) fn split(incoming: Vec<Incoming>) -> (Vec<Prompt>, Vec<NeedsInput>) {
    let mut prompts = Vec::new();
    let mut needing_input = Vec::new();
    for incoming in incoming {
        match incoming {
            Incoming::Prompt(prompt) => prompts.push(prompt),
            Incoming::NeedsInput(needs_input) => needing_input.push(needs_input),
        }
    }
    (prompts, needing_input)
}

struct Backoff {
    delay: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            delay: FIRST_RETRY_DELAY,
        }
    }
}

impl Backoff {
    async fn wait(
        &mut self,
        error: ModelError,
        on_event: &mut (impl FnMut(Event) + Send),
    ) -> Result<(), ModelError> {
        if !error.is_transient() {
            return Err(error);
        }
        on_event(Event::Retrying {
            problem: error.to_string(),
            delay: self.delay,
        });
        tokio::time::sleep(self.delay).await;
        self.delay = (self.delay * 2).min(MAX_RETRY_DELAY);
        Ok(())
    }
}

async fn respond<M: Model, F: FnMut(Event) + Send>(
    model: &M,
    request: &Request,
    on_event: &mut F,
    on_delta: impl Fn(&mut F, Delta) + Send + Sync,
) -> Result<Turn, ModelError> {
    let mut backoff = Backoff::default();
    loop {
        match model
            .respond(request, |delta| on_delta(on_event, delta))
            .await
        {
            Ok(turn) => return Ok(turn),
            Err(error) => backoff.wait(error, on_event).await?,
        }
    }
}

fn make_ids_unique(calls: &mut [ToolCall]) {
    for index in 0..calls.len() {
        let id = &calls[index].id;
        if !id.is_empty() && calls[..index].iter().all(|earlier| earlier.id != *id) {
            continue;
        }
        let unused = (0..)
            .map(|number| format!("call_{number}"))
            .find(|id| calls.iter().all(|call| call.id != *id));
        calls[index].id = unused.unwrap_or_default();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::SandboxConfig;
    use crate::model::FunctionCall;
    use crate::sandbox::Sandbox;
    use crate::session::Outcome;
    use std::collections::VecDeque;
    use std::fs;
    use std::sync::Mutex;

    pub(crate) const MODEL: &str = "scripted";
    pub(crate) const WINDOW: u32 = 200_000;
    const SMALL_MODEL: &str = "small";
    const SMALL_WINDOW: u32 = 20_000;

    pub(crate) struct ScriptedModel {
        turns: Mutex<VecDeque<Result<Turn, ModelError>>>,
        subagent_turns: Mutex<VecDeque<Turn>>,
        requests: Mutex<Vec<Request>>,
        measured: Mutex<Vec<String>>,
    }

    impl ScriptedModel {
        pub(crate) fn new(turns: impl IntoIterator<Item = Turn>) -> &'static Self {
            Self::with_failures(turns.into_iter().map(Ok))
        }

        fn with_failures(
            turns: impl IntoIterator<Item = Result<Turn, ModelError>>,
        ) -> &'static Self {
            Box::leak(Box::new(Self {
                turns: Mutex::new(turns.into_iter().collect()),
                subagent_turns: Mutex::default(),
                requests: Mutex::default(),
                measured: Mutex::default(),
            }))
        }

        pub(crate) fn with_subagents(
            turns: impl IntoIterator<Item = Turn>,
            subagent_turns: impl IntoIterator<Item = Turn>,
        ) -> &'static Self {
            let model = Self::new(turns);
            model.subagent_turns.lock().unwrap().extend(subagent_turns);
            model
        }

        pub(crate) fn last_history(&self) -> Vec<Message> {
            self.requests
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .messages
                .clone()
        }

        fn history(&self, request: usize) -> Vec<Message> {
            self.requests.lock().unwrap()[request].messages.clone()
        }
    }

    impl Model for &'static ScriptedModel {
        async fn respond(
            &self,
            request: &Request,
            _on_delta: impl FnMut(Delta) + Send,
        ) -> Result<Turn, ModelError> {
            self.requests.lock().unwrap().push(request.clone());
            if is_from_subagent(request) {
                let turn = self.subagent_turns.lock().unwrap().pop_front();
                return turn.ok_or_else(rejected);
            }
            self.turns
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(rejected()))
        }

        async fn context_window(&self, model: &str) -> Result<Option<u32>, ModelError> {
            self.measured.lock().unwrap().push(model.into());
            Ok(Some(match model {
                SMALL_MODEL => SMALL_WINDOW,
                _ => WINDOW,
            }))
        }
    }

    fn no_messages() -> UnboundedReceiver<Incoming> {
        unbounded_channel().1
    }

    fn is_from_subagent(request: &Request) -> bool {
        matches!(&request.messages[0], Message::System { content }
            if content.contains("You are a subagent"))
    }

    pub(crate) fn starts(kind: &str) -> Turn {
        let arguments = format!(r#"{{"type":"{kind}","description":"look","prompt":"find it"}}"#);
        calls("subagent", &arguments)
    }

    pub(crate) async fn wait_until(mut is_done: impl FnMut() -> bool) {
        let waiting = async {
            while !is_done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        within_limit(waiting).await;
    }

    pub(crate) async fn within_limit<T>(work: impl Future<Output = T>) -> T {
        let limit = Duration::from_secs(10);
        tokio::time::timeout(limit, work)
            .await
            .expect("waited too long")
    }

    pub(crate) fn shell(command: &str) -> Turn {
        calls(
            "shell",
            &format!(r#"{{"command":"{command}","background":false}}"#),
        )
    }

    fn rejected() -> ModelError {
        ModelError::Status {
            status: 400,
            body: String::new(),
        }
    }

    fn cut_off(turn: Turn) -> Turn {
        Turn {
            finish_reason: CUT_OFF.into(),
            ..turn
        }
    }

    pub(crate) fn says(text: &str) -> Turn {
        Turn {
            text: text.into(),
            finish_reason: "stop".into(),
            ..Turn::default()
        }
    }

    pub(crate) fn calls(name: &str, arguments: &str) -> Turn {
        Turn {
            tool_calls: vec![ToolCall {
                id: "call".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: name.into(),
                    unvalidated_arguments: arguments.into(),
                },
            }],
            finish_reason: "tool_calls".into(),
            ..Turn::default()
        }
    }

    pub(crate) struct Fixture {
        root: tempfile::TempDir,
        tools: Tools,
    }

    impl Fixture {
        pub(crate) fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().join("home");
            fs::create_dir_all(home.join("project")).unwrap();
            let sandbox =
                Sandbox::new(&home.join("project"), &home, SandboxConfig::default()).unwrap();
            Self {
                root,
                tools: Tools::new(sandbox),
            }
        }

        fn skills(&self) -> SkillFinder {
            let project = self.tools.project();
            SkillFinder {
                home: project.parent().unwrap().into(),
                project: project.into(),
                start: project.into(),
            }
        }

        pub(crate) fn project(&self) -> &std::path::Path {
            self.tools.project()
        }

        pub(crate) fn database(&self) -> std::path::PathBuf {
            self.root.path().join("data/barness.db")
        }

        pub(crate) fn agent(&self, model: &'static ScriptedModel) -> Agent<&'static ScriptedModel> {
            let database = self.database();
            let project = self.tools.project();
            let session = match Session::list(&database, Some(project)).unwrap().first() {
                Some(latest) => Session::resume(&database, project, latest.id).unwrap(),
                None => Session::create(&database, project).unwrap(),
            };
            let instructions = Some("use tabs".into());
            Agent::new(
                model,
                MODEL.into(),
                self.tools.clone(),
                session,
                self.skills(),
                "in {project}".into(),
                instructions,
            )
        }
    }

    fn background(command: &str) -> Turn {
        calls(
            "shell",
            &format!(r#"{{"command":"{command}","background":true}}"#),
        )
    }

    fn planning(text: &str) -> Prompt {
        Prompt {
            text: text.into(),
            mode: Mode::Plan,
            model: MODEL.into(),
            skill: None,
        }
    }

    #[tokio::test]
    async fn skills_are_listed_and_a_chosen_one_is_pointed_out() {
        let fixture = Fixture::new();
        let folder = fixture.project().join(".agents/skills/review");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("SKILL.md");
        fs::write(&file, "---\ndescription: reviews code\n---\n").unwrap();
        let model = ScriptedModel::new([says("done")]);
        let prompt = Prompt {
            skill: Some("review".into()),
            ..Prompt::from("/skill review it")
        };
        let mut events = Vec::new();
        fixture
            .agent(model)
            .send(prompt, |event| events.push(event), &mut no_messages())
            .await
            .unwrap();
        let chosen = |name: &str, is_found| Event::SkillChosen {
            name: name.into(),
            is_found,
        };
        assert!(events.contains(&chosen("review", true)));
        let history = model.last_history();
        let [
            Message::System { content: system },
            Message::ModelChanged { .. },
            Message::SkillChosen { name, file: shown },
            Message::User { content },
        ] = history.as_slice()
        else {
            panic!("unexpected history {history:?}");
        };
        assert!(system.contains("reviews code"));
        assert_eq!(
            (name.as_str(), content.as_str()),
            ("review", "/skill review it")
        );
        assert_eq!(*shown, Some(file.display().to_string()));

        let prompt = Prompt {
            skill: Some("gone".into()),
            ..Prompt::from("/skill gone")
        };
        let mut events = Vec::new();
        let _ = fixture
            .agent(model)
            .send(prompt, |event| events.push(event), &mut no_messages())
            .await;
        assert!(events.contains(&chosen("gone", false)));
        assert!(model.last_history().contains(&Message::SkillChosen {
            name: "gone".into(),
            file: None
        }));
    }

    #[tokio::test]
    async fn plan_mode_protects_the_project_until_the_user_switches_back() {
        let fixture = Fixture::new();
        let edit = |path: &str| {
            let arguments = format!(r#"{{"path":"{path}","old_text":"","new_text":"x"}}"#);
            calls("edit", &arguments)
        };
        let model = ScriptedModel::new([
            edit("edited"),
            shell("touch touched"),
            says("the plan"),
            says("more plan"),
            edit("built"),
            says("done"),
        ]);
        let mut agent = fixture.agent(model);
        let mut modes = Vec::new();
        for prompt in [planning("look"), planning("explain"), "go".into()] {
            let follow = |event| {
                if let Event::ModeChanged(mode) = event {
                    modes.push(mode);
                }
            };
            agent
                .send(prompt, follow, &mut no_messages())
                .await
                .unwrap();
        }
        assert_eq!(modes, [Mode::Plan, Mode::Build]);
        let exists = |file| fixture.project().join(file).exists();
        assert!(!exists("edited") && !exists("touched") && exists("built"));

        let requests = model.requests.lock().unwrap();
        let tools = |request: &Request| format!("{:?}", request.tools);
        assert!(
            requests
                .iter()
                .all(|request| tools(request) == tools(&requests[0]))
        );
        assert!(matches!(
            requests[0].messages.as_slice(),
            [_, Message::ModeChanged { mode: Mode::Plan }, Message::ModelChanged { .. }, Message::User { content }]
                if content == "look"
        ));
    }

    #[tokio::test]
    async fn subagents_started_in_plan_mode_cannot_change_the_project() {
        let fixture = Fixture::new();
        let model = ScriptedModel::with_subagents(
            [starts("general"), says("waiting"), says("done")],
            [shell("touch touched"), says("failed")],
        );
        fixture
            .agent(model)
            .send(planning("go"), |_| {}, &mut no_messages())
            .await
            .unwrap();
        assert!(!fixture.project().join("touched").exists());
        let requests = model.requests.lock().unwrap();
        let request = requests.iter().find(|request| is_from_subagent(request));
        assert!(
            matches!(&request.unwrap().messages[0], Message::System { content }
            if content.contains("You cannot change the project"))
        );
    }

    #[tokio::test]
    async fn a_session_needing_input_wakes_the_agent_or_waits_for_its_next_step() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([says("first"), shell("true"), says("second")]);
        let needs_input = |session| NeedsInput {
            session,
            project: "/p".into(),
            outcome: Outcome::Finished,
        };
        let mut agent = fixture.agent(model);
        let woken = Input::Incoming(Incoming::NeedsInput(needs_input(3)));
        let mut events = Vec::new();
        agent
            .send(woken, |event| events.push(event), &mut no_messages())
            .await
            .unwrap();
        assert!(events.contains(&Event::SessionNeedsInput(needs_input(3))));

        let (sender, mut messages) = unbounded_channel();
        let mut later = Some(needs_input(4));
        let follow = |event| {
            if matches!(event, Event::ToolFinished { .. })
                && let Some(later) = later.take()
            {
                sender.send(Incoming::NeedsInput(later)).unwrap();
            }
        };
        agent.send("go", follow, &mut messages).await.unwrap();
        let history = model.last_history();
        for session in [3, 4] {
            assert!(history.contains(&Message::SessionNeedsInput(needs_input(session))));
        }
        assert!(!history.iter().any(|message| matches!(message,
            Message::User { content } if content.contains("needs input"))));
    }

    #[tokio::test]
    async fn the_agent_and_its_subagents_use_the_model_of_the_latest_prompt() {
        let fixture = Fixture::new();
        let model = ScriptedModel::with_subagents(
            [
                says("first"),
                says("same"),
                starts("explore"),
                says("waiting"),
                says("done"),
            ],
            [says("found it")],
        );
        let mut agent = fixture.agent(model);
        let mut used = Vec::new();
        for (text, name) in [("a", "small"), ("b", "small"), ("c", "large")] {
            let prompt = Prompt {
                model: name.into(),
                ..Prompt::from(text)
            };
            let on_event = |event| {
                if let Event::ModelChanged(model) = event {
                    used.push(model);
                }
            };
            agent
                .send(prompt, on_event, &mut no_messages())
                .await
                .unwrap();
        }
        assert_eq!(used, ["small", "large"]);
        assert_eq!(*model.measured.lock().unwrap(), ["small", "large"]);
        let requests = model.requests.lock().unwrap();
        assert!(requests.iter().any(is_from_subagent));
        for (index, request) in requests.iter().enumerate() {
            let expected = if index < 2 { "small" } else { "large" };
            assert_eq!(request.model, expected);
        }
    }

    #[tokio::test]
    async fn the_last_of_several_waiting_prompts_decides_the_model() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([says("done")]);
        let (sender, mut inbox) = unbounded_channel();
        for name in ["small", "large"] {
            let waiting = Prompt {
                model: name.into(),
                ..Prompt::from(name)
            };
            sender.send(Incoming::Prompt(waiting)).unwrap();
        }
        fixture
            .agent(model)
            .send("go", |_| {}, &mut inbox)
            .await
            .unwrap();
        assert_eq!(model.requests.lock().unwrap()[0].model, "large");
    }

    #[tokio::test]
    async fn a_reopened_session_keeps_its_model() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([says("done")]);
        let prompt = Prompt {
            model: "large".into(),
            ..Prompt::from("go")
        };
        let mut agent = fixture.agent(model);
        assert_eq!(agent.model_name(), MODEL);
        agent
            .send(prompt, |_| {}, &mut no_messages())
            .await
            .unwrap();
        drop(agent);
        assert_eq!(fixture.agent(model).model_name(), "large");
    }

    #[tokio::test]
    async fn a_window_found_at_opening_counts_only_for_its_own_model() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([says("one"), says("two")]);
        let mut agent = fixture.agent(model);
        let window = agent.find_window().await;
        agent.opened(window.clone());
        agent.send("go", |_| {}, &mut no_messages()).await.unwrap();
        assert_eq!(*model.measured.lock().unwrap(), [MODEL]);

        let switch = Prompt {
            model: SMALL_MODEL.into(),
            ..Prompt::from("go")
        };
        agent
            .send(switch, |_| {}, &mut no_messages())
            .await
            .unwrap();
        agent.opened(window);
        assert_eq!(agent.window_tokens(), Some(SMALL_WINDOW));
    }

    #[tokio::test]
    async fn switching_to_a_smaller_model_during_work_summarizes_what_does_not_fit() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([shell("echo hi"), says("the note"), says("done")]);
        let long_prompt = "x".repeat(SMALL_WINDOW as usize * 4);
        let (sender, mut inbox) = unbounded_channel();
        let mut events = Vec::new();
        let on_event = |event| {
            if matches!(event, Event::ToolStarted { .. }) {
                let switch = Prompt {
                    model: SMALL_MODEL.into(),
                    ..Prompt::from("continue")
                };
                sender.send(Incoming::Prompt(switch)).unwrap();
            }
            events.push(event);
        };
        fixture
            .agent(model)
            .send(long_prompt.as_str(), on_event, &mut inbox)
            .await
            .unwrap();
        let windows: Vec<u32> = events
            .iter()
            .filter_map(|event| match event {
                Event::ContextUsed(usage) => usage.window,
                _ => None,
            })
            .collect();
        assert_eq!(windows[0], WINDOW);
        assert_eq!(windows.last(), Some(&SMALL_WINDOW));
        assert!(events.contains(&Event::Summarized("the note".into())));
        let requests = model.requests.lock().unwrap();
        let used: Vec<&str> = requests.iter().map(|request| &*request.model).collect();
        assert_eq!(used, [MODEL, SMALL_MODEL, SMALL_MODEL]);
    }

    #[tokio::test]
    async fn a_message_sent_during_work_can_change_the_mode() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([shell("touch before"), shell("touch after"), says("done")]);
        let (sender, mut messages) = unbounded_channel();
        let mut later = Some(planning("only plan"));
        let follow = |event| {
            if matches!(event, Event::ToolFinished { .. })
                && let Some(prompt) = later.take()
            {
                sender.send(Incoming::Prompt(prompt)).unwrap();
            }
        };
        fixture
            .agent(model)
            .send("go", follow, &mut messages)
            .await
            .unwrap();
        assert!(fixture.project().join("before").exists());
        assert!(!fixture.project().join("after").exists());
    }

    #[tokio::test]
    async fn a_subagent_waits_for_its_background_commands() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([
            background("sleep 0.5; echo found; exit 3"),
            says("waiting"),
            says("done"),
        ]);
        let mut agent = fixture.agent(model);
        agent.is_subagent = true;
        agent.send("go", |_| {}, &mut no_messages()).await.unwrap();
        assert!(matches!(
            model.last_history().as_slice(),
            [.., Message::Tool { content: started, .. }, _, Message::CommandEnded { command: 1, content, ending: Ending::Exited(Exit::Code(3)), took: Some(took) }]
                if *took >= Duration::from_millis(500) && started.contains("background command 1") && content == "found\n[exit code 3]"
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn commands_moved_to_the_background_are_awaited_unlike_background_ones() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([
            Turn {
                tool_calls: [background("sleep 30"), shell("sleep 30")]
                    .into_iter()
                    .flat_map(|turn| turn.tool_calls)
                    .collect(),
                ..says("")
            },
            says("done"),
        ]);
        let mut running = Vec::new();
        fixture
            .agent(model)
            .send(
                "go",
                |event| {
                    if let Event::CommandsRunning(commands) = event {
                        let awaited = commands.iter().map(|command| command.is_awaited);
                        running.push(awaited.collect::<Vec<_>>());
                    }
                },
                &mut no_messages(),
            )
            .await
            .unwrap();
        assert_eq!(running, [vec![false], vec![false, true]]);
    }

    #[tokio::test]
    async fn parallel_results_are_shown_as_they_finish_and_read_in_the_order_of_the_calls() {
        let fixture = Fixture::new();
        let call = |id: &str, turn: Turn| ToolCall {
            id: id.into(),
            ..turn.tool_calls[0].clone()
        };
        let model = ScriptedModel::new([
            Turn {
                tool_calls: vec![
                    call("slow", shell("sleep 1")),
                    call("fast", shell("true")),
                    call("server", background("sleep 30")),
                ],
                ..says("")
            },
            says("done"),
        ]);
        let mut finished = Vec::new();
        fixture
            .agent(model)
            .send(
                "go",
                |event| {
                    if let Event::ToolFinished {
                        id,
                        background_command,
                        ..
                    } = event
                    {
                        finished.push((id, background_command.is_some()));
                    }
                },
                &mut no_messages(),
            )
            .await
            .unwrap();
        let slow = finished.pop();
        assert_eq!(slow, Some(("slow".into(), false)));
        finished.sort();
        assert_eq!(finished, [("fast".into(), false), ("server".into(), true)]);
        let read: Vec<String> = model
            .last_history()
            .into_iter()
            .filter_map(|message| match message {
                Message::Tool { tool_call_id, .. } => Some(tool_call_id),
                _ => None,
            })
            .collect();
        assert_eq!(read, ["slow", "fast", "server"]);
    }

    #[tokio::test]
    async fn the_agent_can_stop_a_background_command() {
        let fixture = Fixture::new();
        let stop = |number| calls("stop_command", &format!(r#"{{"command":{number}}}"#));
        let model = ScriptedModel::new([
            background("echo output; sleep 2; touch late.txt"),
            shell("sleep 0.5"),
            stop(1),
            stop(7),
            shell("sleep 2"),
            says("done"),
        ]);
        let mut agent = fixture.agent(model);
        agent.send("go", |_| {}, &mut no_messages()).await.unwrap();
        let history = model.last_history();
        assert!(
            history.iter().any(|message| matches!(message,
                Message::CommandEnded { command: 1, content, ending: Ending::Exited(Exit::Stopped), .. }
                    if content == "output\n[stopped on request]")),
            "{history:?}"
        );
        assert!(history.iter().any(|message| matches!(message,
            Message::Tool { content, .. } if content.contains("command 7 is not running"))));
        assert!(!fixture.project().join("late.txt").exists());
    }

    #[tokio::test]
    async fn runs_tools_until_the_model_is_finished() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([
            calls(
                "shell",
                r#"{"command":"echo made > made.txt","background":false}"#,
            ),
            says("done"),
        ]);
        let mut events = Vec::new();
        fixture
            .agent(model)
            .send(
                "make a file",
                |event| events.push(event),
                &mut no_messages(),
            )
            .await
            .unwrap();

        assert!(fixture.tools.project().join("made.txt").exists());
        assert!(matches!(
            events.as_slice(),
            [
                Event::ModelChanged(_),
                Event::ContextUsed(_),
                Event::ContextUsed(_),
                Event::ToolStarted { .. },
                Event::ToolFinished {
                    output: ToolOutput {
                        ending: Ending::Exited(Exit::Code(0)),
                        ..
                    },
                    background_command: None,
                    ..
                },
                Event::ContextUsed(_),
                Event::ContextUsed(_),
            ]
        ));
        assert!(matches!(
            model.history(1).as_slice(),
            [
                Message::System { .. },
                Message::ModelChanged { .. },
                Message::User { .. },
                Message::Assistant { .. },
                Message::Tool { .. }
            ]
        ));
    }

    fn used_tokens(events: &[Event]) -> Vec<u32> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::ContextUsed(usage) => Some(usage.tokens),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn reports_how_much_of_the_window_is_used_before_and_after_each_answer() {
        let fixture = Fixture::new();
        let measured = |tokens, turn| Turn {
            context_tokens: Some(tokens),
            ..turn
        };
        let print = r#"{"command":"head -c 3000 /dev/zero | tr '\\0' x","background":false}"#;
        let model = ScriptedModel::new([
            measured(1050, calls("shell", print)),
            measured(1850, says("done")),
        ]);
        let mut events = Vec::new();
        fixture
            .agent(model)
            .send("hi", |event| events.push(event), &mut no_messages())
            .await
            .unwrap();
        let used = used_tokens(&events);
        assert_eq!((used[1], used[3], used.len()), (1050, 1850, 4));
        assert!((2050..2070).contains(&used[2]), "{used:?}");
    }

    #[tokio::test]
    async fn a_full_context_is_summarized_and_the_work_continues() {
        let fixture = Fixture::new();
        let nearly_full = |mut turn: Turn| {
            turn.context_tokens = Some(WINDOW * 9 / 10);
            turn
        };
        let model = ScriptedModel::new([
            calls(
                "shell",
                r#"{"command":"echo first-output","background":false}"#,
            ),
            nearly_full(calls(
                "shell",
                r#"{"command":"echo second-output","background":false}"#,
            )),
            says("the note"),
            says("done"),
        ]);
        let long_prompt = format!("goal {}", "x".repeat(WINDOW as usize));
        let mut events = Vec::new();
        fixture
            .agent(model)
            .send(
                long_prompt.as_str(),
                |event| events.push(event),
                &mut no_messages(),
            )
            .await
            .unwrap();

        let summarized = Event::Summarized("the note".into());
        let end = events.iter().position(|event| *event == summarized);
        let (before, after) = events.split_at(end.unwrap());
        let last_before = *used_tokens(before).last().unwrap();
        assert!(last_before > WINDOW * 9 / 10);
        assert!(used_tokens(after)[0] < last_before);
        let summary_request = format!("{:?}", model.history(2));
        assert!(summary_request.contains("goal x"));
        let continued = model.history(3);
        let [
            Message::System { .. },
            Message::User { content: handover },
            kept @ ..,
        ] = continued.as_slice()
        else {
            panic!("unexpected history {continued:?}");
        };
        assert!(handover.contains("the note") && handover.ends_with(&long_prompt));
        assert!(format!("{kept:?}").contains("second-output"));
        assert!(matches!(kept[0], Message::Assistant { .. }));
        assert_eq!(fixture.agent(model).session.context()[..4], continued[..4]);
    }

    #[tokio::test]
    async fn unusable_summaries_are_retried_and_never_saved() {
        let full = || Turn {
            context_tokens: Some(WINDOW),
            ..calls("unknown", "{}")
        };
        let fixture = Fixture::new();
        let usable = ScriptedModel::new([
            full(),
            says(" "),
            cut_off(says("half a no")),
            says("note"),
            says("done"),
        ]);
        let mut agent = fixture.agent(usable);
        agent.send("go", |_| {}, &mut no_messages()).await.unwrap();
        assert!(format!("{:?}", agent.session.context()).contains("note"));

        let fixture = Fixture::new();
        let unusable = ScriptedModel::new([full(), says(""), says(""), says("")]);
        let mut agent = fixture.agent(unusable);
        let result = agent.send("go", |_| {}, &mut no_messages()).await;
        assert!(matches!(result, Err(AgentError::NoSummary)));
        assert_eq!(agent.session.context(), agent.session.messages());
    }

    #[tokio::test]
    async fn an_answer_cut_off_by_a_full_window_is_asked_for_again() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([
            calls("unknown", "{}"),
            Turn {
                context_tokens: Some(WINDOW),
                ..cut_off(says("half an ans"))
            },
            says("note"),
            says("whole answer"),
        ]);
        let mut agent = fixture.agent(model);
        agent.send("go", |_| {}, &mut no_messages()).await.unwrap();
        let log = format!("{:?}", agent.session.messages());
        assert!(log.contains("whole answer") && !log.contains("half an ans"));
    }

    #[tokio::test]
    async fn an_answer_cut_off_by_the_output_limit_is_continued() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([cut_off(says("first half")), says(" second half")]);
        let mut agent = fixture.agent(model);
        let mut events = Vec::new();
        agent
            .send("go", |event| events.push(event), &mut no_messages())
            .await
            .unwrap();
        assert!(events.contains(&Event::CutOff));
        let request = model.last_history();
        assert!(matches!(&request[request.len() - 2..],
            [Message::Assistant { content, .. }, Message::User { content: asked }]
                if content == "first half" && asked == CONTINUE_CUT_OFF));
        let answers: Vec<&str> = agent
            .session
            .messages()
            .iter()
            .filter_map(|message| match message {
                Message::Assistant { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(answers, ["first half", " second half"]);
    }

    #[tokio::test]
    async fn an_answer_cut_off_again_and_again_stops() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([
            cut_off(says("one")),
            cut_off(says("two")),
            cut_off(says("three")),
        ]);
        let result = fixture
            .agent(model)
            .send("go", |_| {}, &mut no_messages())
            .await;
        assert!(matches!(result, Err(AgentError::CutOff)));
    }

    #[tokio::test(start_paused = true)]
    async fn server_failures_are_retried_with_growing_delays() {
        let fixture = Fixture::new();
        let failures = (0..8).map(|_| Err(ModelError::Truncated));
        let model = ScriptedModel::with_failures(failures.chain([Ok(says("back"))]));
        let mut delays = Vec::new();
        fixture
            .agent(model)
            .send(
                "go",
                |event| {
                    if let Event::Retrying { delay, .. } = event {
                        delays.push(delay.as_secs());
                    }
                },
                &mut no_messages(),
            )
            .await
            .unwrap();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60]);
    }

    #[tokio::test]
    async fn rejected_requests_are_not_retried() {
        let fixture = Fixture::new();
        let model = ScriptedModel::with_failures([Err(rejected())]);
        let result = fixture
            .agent(model)
            .send("go", |_| {}, &mut no_messages())
            .await;
        assert!(matches!(result, Err(AgentError::Model(_))));
        assert_eq!(model.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn output_limits_grow_with_the_window_and_are_shared_by_parallel_calls() {
        let model = ScriptedModel::new([]);
        let mut agent = Fixture::new().agent(model);
        for (window, calls, expected) in [
            (200_000, 1, 60_000),
            (200_000, 2, 60_000),
            (200_000, 4, 30_000),
            (32_768, 1, 9_830),
            (200_000, 50, 1_000),
        ] {
            agent.window = Some(Window {
                model: MODEL.into(),
                tokens: Some(window),
            });
            assert_eq!(agent.max_output_bytes(calls), expected);
        }
    }

    #[tokio::test]
    async fn the_system_prompt_names_the_project_and_includes_its_instructions() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([says("hi")]);
        fixture
            .agent(model)
            .send("go", |_| {}, &mut no_messages())
            .await
            .unwrap();
        let project = fixture.tools.project().display().to_string();
        assert!(matches!(&model.history(0)[0], Message::System { content }
            if content.starts_with(&format!("in {project}")) && content.contains("use tabs")));
    }

    #[tokio::test]
    async fn a_first_prompt_that_fills_the_window_leaves_nothing_to_summarize() {
        for mode in [Mode::Build, Mode::Plan] {
            let model = ScriptedModel::new([says("done")]);
            let prompt = Prompt {
                mode,
                ..Prompt::from("x".repeat(WINDOW as usize * 3).as_str())
            };
            Fixture::new()
                .agent(model)
                .send(prompt, |_| {}, &mut no_messages())
                .await
                .unwrap();
            assert_eq!(model.requests.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_rejected_summary_request_is_retried_with_less_input() {
        let fixture = Fixture::new();
        let full = Turn {
            context_tokens: Some(WINDOW * 9 / 10),
            ..calls("shell", r#"{"command":"echo output","background":false}"#)
        };
        let model = ScriptedModel::with_failures([
            Ok(full),
            Err(rejected()),
            Ok(says("the note")),
            Ok(says("done")),
        ]);
        let prompt = Prompt {
            model: "large".into(),
            ..Prompt::from("x".repeat(WINDOW as usize * 3).as_str())
        };
        fixture
            .agent(model)
            .send(prompt, |_| {}, &mut no_messages())
            .await
            .unwrap();

        let requests = model.requests.lock().unwrap().clone();
        assert!(requests.iter().all(|request| request.model == "large"));
        let size = |request| format!("{:?}", model.history(request)).len();
        assert!(size(2) < size(1));
    }

    #[tokio::test]
    async fn a_report_wakes_the_parent_after_its_turn_ended() {
        let fixture = Fixture::new();
        let model = ScriptedModel::with_subagents(
            [starts("explore"), says("waiting"), says("done")],
            [
                calls("edit", r#"{"path":"x","old_text":"","new_text":"x"}"#),
                shell("sleep 0.3; touch y"),
                says("found it"),
            ],
        );
        let mut events = Vec::new();
        fixture
            .agent(model)
            .send("go", |event| events.push(event), &mut no_messages())
            .await
            .unwrap();

        let history = model.last_history();
        let [
            ..,
            Message::Assistant { .. },
            Message::Report { content, .. },
        ] = history.as_slice()
        else {
            panic!("unexpected history {history:?}");
        };
        assert!(content.contains("look") && content.contains("found it"));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::SubagentFinished { problem: None, .. }))
        );
        for file in ["x", "y"] {
            assert!(!fixture.tools.project().join(file).exists());
        }

        let requests = model.requests.lock().unwrap();
        for request in requests.iter() {
            let tools: Vec<&str> = request
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect();
            if is_from_subagent(request) {
                assert_eq!(tools, ["read", "shell", "stop_command"]);
                assert!(matches!(&request.messages[2], Message::User { content }
                    if content == "find it"));
            } else {
                assert_eq!(
                    tools,
                    [
                        "read",
                        "shell",
                        "stop_command",
                        "edit",
                        "subagent",
                        "question"
                    ]
                );
            }
        }
    }

    #[tokio::test]
    async fn an_empty_answer_is_asked_again_and_not_kept() {
        let fixture = Fixture::new();
        let only_thinks = || Turn {
            reasoning: "hmm".into(),
            ..says(" ")
        };
        let model = ScriptedModel::new([only_thinks(), only_thinks(), says("done")]);
        let mut agent = fixture.agent(model);
        agent.send("go", |_| {}, &mut no_messages()).await.unwrap();
        assert!(
            matches!(model.last_history().last(), Some(Message::User { content })
            if content == EMPTY_ANSWER)
        );
        assert!(matches!(
            agent.session.messages(),
            [
                Message::System { .. },
                Message::ModelChanged { .. },
                Message::User { .. },
                Message::Assistant { .. }
            ]
        ));
        assert_eq!(
            Session::recent_prompts(&fixture.database(), fixture.project()).unwrap(),
            ["go"]
        );
    }

    #[tokio::test]
    async fn repeated_empty_answers_end_the_run_with_an_error() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new(vec![says(""); MAX_EMPTY_ANSWERS]);
        let result = fixture
            .agent(model)
            .send("go", |_| {}, &mut no_messages())
            .await;
        assert!(matches!(result, Err(AgentError::NoAnswer)));
    }

    #[tokio::test]
    async fn calls_in_one_answer_run_together_and_keep_their_order() {
        let fixture = Fixture::new();
        let mut both = shell("until [ -e ready ]; do sleep 0.05; done; echo first");
        both.tool_calls
            .extend(shell("touch ready; echo second").tool_calls);
        let model = ScriptedModel::new([both, says("done")]);
        let started = std::time::Instant::now();
        fixture
            .agent(model)
            .send("go", |_| {}, &mut no_messages())
            .await
            .unwrap();

        assert!(started.elapsed() < Duration::from_secs(30));
        let history = model.last_history();
        assert!(matches!(
            history.as_slice(),
            [.., Message::Tool { content: first, .. }, Message::Tool { content: second, .. }]
                if first.starts_with("first") && second.starts_with("second")
        ));
    }

    #[test]
    fn missing_and_repeated_call_ids_are_replaced() {
        let mut calls: Vec<ToolCall> = ["", "a", "a", "", "call_0"]
            .map(|id| ToolCall {
                id: id.into(),
                ..shell("true").tool_calls[0].clone()
            })
            .into();
        make_ids_unique(&mut calls);
        let ids: Vec<&str> = calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(ids, ["call_1", "a", "call_2", "call_3", "call_0"]);
    }

    #[tokio::test]
    async fn failed_subagents_are_reported() {
        let fixture = Fixture::new();
        let mut two = starts("general");
        two.tool_calls = vec![two.tool_calls[0].clone(); 2];
        let model = ScriptedModel::with_subagents(
            [two, says("waiting"), says("waiting"), says("done")],
            [],
        );
        let mut problems = 0;
        fixture
            .agent(model)
            .send(
                "go",
                |event| {
                    if let Event::SubagentFinished { problem, .. } = event {
                        problems += usize::from(problem.is_some());
                    }
                },
                &mut no_messages(),
            )
            .await
            .unwrap();
        assert_eq!(problems, 2);
    }

    #[tokio::test]
    async fn messages_sent_during_work_are_read_before_the_next_step() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([calls("unknown", "{}"), says("done"), says("really done")]);
        let (sender, mut messages) = unbounded_channel();
        let mut later = vec!["one more thing"];
        let mut events = Vec::new();
        fixture
            .agent(model)
            .send(
                "go",
                |event| {
                    if matches!(event, Event::ToolFinished { .. }) {
                        sender.send(Incoming::Prompt("wrong file".into())).unwrap();
                    }
                    if events.contains(&Event::UserMessage("wrong file".into()))
                        && let Some(message) = later.pop()
                    {
                        sender.send(Incoming::Prompt(message.into())).unwrap();
                    }
                    events.push(event);
                },
                &mut messages,
            )
            .await
            .unwrap();

        assert!(events.contains(&Event::UserMessage("wrong file".into())));
        assert!(matches!(
            model.history(1).as_slice(),
            [.., Message::Tool { .. }, Message::User { content }] if content == "wrong file"
        ));
        assert!(matches!(
            model.history(2).as_slice(),
            [.., Message::Assistant { content, .. }, Message::User { content: later }]
                if content == "done" && later == "one more thing"
        ));
    }

    #[tokio::test]
    async fn unparseable_arguments_are_reported() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([calls("shell", r#"{"command":"#), says("sorry")]);
        fixture
            .agent(model)
            .send("go", |_| {}, &mut no_messages())
            .await
            .unwrap();

        let history = model.history(1);
        let [.., Message::Tool { content, .. }] = history.as_slice() else {
            panic!("unexpected history {history:?}");
        };
        assert!(content.contains("invalid arguments"));
    }

    #[tokio::test]
    async fn a_cancelled_tool_stops_and_is_answered_on_resume() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([
            calls(
                "shell",
                r#"{"command":"sleep 2; touch late.txt","background":false}"#,
            ),
            says("resumed"),
        ]);
        let mut agent = fixture.agent(model);
        let cancelled = tokio::time::timeout(
            Duration::from_millis(500),
            agent.send("go", |_| {}, &mut no_messages()),
        )
        .await;
        assert!(cancelled.is_err());
        drop(agent);

        let mut resumed = fixture.agent(model);
        resumed
            .send("continue", |_| {}, &mut no_messages())
            .await
            .unwrap();
        let history = model.history(1);
        let [.., Message::Tool { content, .. }, Message::User { .. }] = history.as_slice() else {
            panic!("unexpected history {history:?}");
        };
        assert_eq!(*content, failure(INTERRUPTED).content);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!fixture.tools.project().join("late.txt").exists());
    }

    #[tokio::test]
    async fn long_tasks_run_until_the_model_is_finished() {
        let fixture = Fixture::new();
        let steps = (0..200).map(|_| calls("unknown", "{}"));
        let model = ScriptedModel::new(steps.chain([says("done")]));
        fixture
            .agent(model)
            .send("go", |_| {}, &mut no_messages())
            .await
            .unwrap();
        assert_eq!(model.requests.lock().unwrap().len(), 201);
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
