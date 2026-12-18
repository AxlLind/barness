use std::time::Duration;

use serde_json::{Map, Value};

use crate::compaction;
use crate::model::{Delta, Message, Model, ModelError, Request, ToolCall, Turn};
use crate::session::{Session, SessionError};
use crate::tools::{ToolOutput, Tools};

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
const CUT_OFF: &str = "length";
const INTERRUPTED: &str = "error: interrupted before this tool finished; its effects are unknown";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsage {
    pub tokens: u32,
    pub window: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Delta(Delta),
    ContextUsed(ContextUsage),
    UserMessage(String),
    Summarizing,
    Summarized(String),
    Retrying { problem: String, delay: Duration },
    ToolStarted { name: String, arguments: String },
    ToolFinished(ToolOutput),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Finished,
    ResponseTooLong,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("the context is full and the model did not write a usable summary")]
    NoSummary,
}

struct Measurement {
    tokens: usize,
    messages: usize,
}

pub struct Agent<M> {
    model: M,
    tools: Tools,
    session: Session,
    system_prompt: String,
    project_instructions: Option<String>,
    context_window: Option<u32>,
    measurement: Option<Measurement>,
}

impl<M: Model> Agent<M> {
    pub fn new(
        model: M,
        tools: Tools,
        session: Session,
        system_prompt: String,
        project_instructions: Option<String>,
    ) -> Self {
        Self {
            model,
            tools,
            session,
            system_prompt,
            project_instructions,
            context_window: None,
            measurement: None,
        }
    }

    pub fn session_id(&self) -> i64 {
        self.session.id()
    }

    pub async fn send(
        &mut self,
        prompt: &str,
        mut on_event: impl FnMut(Event) + Send,
        mut take_message: impl FnMut() -> Option<String>,
    ) -> Result<StopReason, AgentError> {
        self.prepare_history()?;
        self.session.append(Message::user(prompt))?;

        if self.context_window.is_none() {
            let mut backoff = Backoff::default();
            self.context_window = loop {
                match self.model.context_window().await {
                    Ok(window) => break window,
                    Err(error) => backoff.wait(error, &mut on_event).await?,
                }
            };
        }

        let mut is_finished = false;
        loop {
            if let Some(message) = take_message() {
                self.session.append(Message::user(&message))?;
                on_event(Event::UserMessage(message));
            } else if is_finished {
                return Ok(StopReason::Finished);
            }
            self.summarize_if_full(&mut on_event).await?;
            let request = Request {
                messages: self.session.context(),
                tools: Tools::specs(self.tools.access()),
                max_tokens: None,
                thinking: true,
            };
            let turn = respond(&self.model, &request, &mut on_event, |on_event, delta| {
                on_event(Event::Delta(delta));
            })
            .await?;

            let tokens = turn.prompt_tokens + turn.completion_tokens;
            self.measurement = Some(Measurement {
                tokens: tokens as usize,
                messages: self.session.messages().len(),
            });
            on_event(Event::ContextUsed(ContextUsage {
                tokens,
                window: self.context_window,
            }));

            let is_cut_off = turn.finish_reason == CUT_OFF && turn.tool_calls.is_empty();
            if is_cut_off && self.summarize_if_full(&mut on_event).await? {
                continue;
            }
            self.session
                .append(message_with_parseable_arguments(&turn))?;
            if let Some(measurement) = &mut self.measurement {
                measurement.messages = self.session.messages().len();
            }
            if is_cut_off {
                return Ok(StopReason::ResponseTooLong);
            }
            is_finished = turn.tool_calls.is_empty();
            let max_output_bytes = self.max_output_bytes(turn.tool_calls.len());
            for call in turn.tool_calls {
                on_event(Event::ToolStarted {
                    name: call.function.name.clone(),
                    arguments: call.function.unvalidated_arguments.clone(),
                });
                let output = self.tools.run(&call.function, max_output_bytes).await;
                self.session
                    .append(Message::tool_result(&call, output.content.clone()))?;
                on_event(Event::ToolFinished(output));
            }
        }
    }

    async fn summarize_if_full(
        &mut self,
        on_event: &mut (impl FnMut(Event) + Send),
    ) -> Result<bool, AgentError> {
        let Some(window) = self.context_window.map(|tokens| tokens as usize) else {
            return Ok(false);
        };
        if self.estimated_tokens() * 100 < window * SUMMARIZE_AT_WINDOW_PERCENT {
            return Ok(false);
        }
        let bytes = |percent| window * MIN_BYTES_PER_TOKEN * percent / 100;
        let messages = self.session.messages();
        let start = self.session.first_unsummarized();
        let Some(first_kept) = [bytes(KEPT_WINDOW_PERCENT), 0]
            .into_iter()
            .map(|budget| compaction::first_kept(messages, start, budget))
            .find(|&first_kept| first_kept > start)
        else {
            return Ok(false);
        };

        on_event(Event::Summarizing);
        let mut replaced = self.session.context();
        replaced.truncate(replaced.len() - (messages.len() - first_kept));
        let mut failure = AgentError::NoSummary;
        for percent in SUMMARY_INPUT_WINDOW_PERCENTS {
            let request = Request {
                messages: compaction::summary_request(&replaced, bytes(percent)),
                tools: Vec::new(),
                max_tokens: None,
                thinking: true,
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
            self.measurement = None;
            on_event(Event::Summarized(summary));
            return Ok(true);
        }
        Err(failure)
    }

    fn estimated_tokens(&self) -> usize {
        let bytes = |messages: &[Message]| messages.iter().map(compaction::size).sum::<usize>();
        match &self.measurement {
            Some(Measurement { tokens, messages }) => {
                tokens + bytes(&self.session.messages()[*messages..]) / MIN_BYTES_PER_TOKEN
            }
            None => bytes(&self.session.context()) / MIN_BYTES_PER_TOKEN,
        }
    }

    fn max_output_bytes(&self, calls: usize) -> usize {
        let window = self.context_window.unwrap_or(ASSUMED_WINDOW) as usize;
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
            self.session.append(Message::system(prompt))?;
        }
        for call in self.session.unanswered_tool_calls() {
            self.session
                .append(Message::tool_result(&call, INTERRUPTED))?;
        }
        Ok(())
    }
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

fn message_with_parseable_arguments(turn: &Turn) -> Message {
    let mut message = turn.to_message();
    if let Message::Assistant { tool_calls, .. } = &mut message {
        for ToolCall { function, .. } in tool_calls {
            if serde_json::from_str::<Map<String, Value>>(&function.unvalidated_arguments).is_err()
            {
                function.unvalidated_arguments = "{}".into();
            }
        }
    }
    message
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::SandboxConfig;
    use crate::model::FunctionCall;
    use crate::sandbox::Sandbox;
    use std::collections::VecDeque;
    use std::fs;
    use std::sync::Mutex;

    const WINDOW: u32 = 200_000;

    pub(crate) struct ScriptedModel {
        turns: Mutex<VecDeque<Result<Turn, ModelError>>>,
        requests: Mutex<Vec<Request>>,
    }

    impl ScriptedModel {
        pub(crate) fn new(turns: impl IntoIterator<Item = Turn>) -> Self {
            Self::with_failures(turns.into_iter().map(Ok))
        }

        fn with_failures(turns: impl IntoIterator<Item = Result<Turn, ModelError>>) -> Self {
            Self {
                turns: Mutex::new(turns.into_iter().collect()),
                requests: Mutex::default(),
            }
        }

        fn history(&self, request: usize) -> Vec<Message> {
            self.requests.lock().unwrap()[request].messages.clone()
        }
    }

    impl Model for &ScriptedModel {
        async fn respond(
            &self,
            request: &Request,
            _on_delta: impl FnMut(Delta) + Send,
        ) -> Result<Turn, ModelError> {
            self.requests.lock().unwrap().push(request.clone());
            self.turns
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(rejected()))
        }

        async fn context_window(&self) -> Result<Option<u32>, ModelError> {
            Ok(Some(WINDOW))
        }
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

        pub(crate) fn skip_session_id(&self) {
            let database = self.root.path().join("data/barness.db");
            Session::create(&database, self.root.path(), None).unwrap();
        }

        pub(crate) fn agent<'a>(&self, model: &'a ScriptedModel) -> Agent<&'a ScriptedModel> {
            let database = self.root.path().join("data/barness.db");
            let project = self.tools.project();
            let session = Session::resume_latest(&database, project)
                .unwrap()
                .unwrap_or_else(|| Session::create(&database, project, None).unwrap());
            let instructions = Some("use tabs".into());
            Agent::new(
                model,
                self.tools.clone(),
                session,
                "in {project}".into(),
                instructions,
            )
        }
    }

    #[tokio::test]
    async fn runs_tools_until_the_model_is_finished() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([
            calls(
                "shell",
                r#"{"command":"echo made > made.txt","timeout_seconds":20}"#,
            ),
            says("done"),
        ]);
        let mut events = Vec::new();
        let stop = fixture
            .agent(&model)
            .send("make a file", |event| events.push(event), || None)
            .await
            .unwrap();

        assert_eq!(stop, StopReason::Finished);
        assert!(fixture.tools.project().join("made.txt").exists());
        assert!(matches!(
            events.as_slice(),
            [
                Event::ContextUsed(_),
                Event::ToolStarted { .. },
                Event::ToolFinished(ToolOutput {
                    is_error: false,
                    ..
                }),
                Event::ContextUsed(_),
            ]
        ));
        assert!(matches!(
            model.history(1).as_slice(),
            [
                Message::System { .. },
                Message::User { .. },
                Message::Assistant { .. },
                Message::Tool { .. }
            ]
        ));
    }

    #[tokio::test]
    async fn reports_how_much_of_the_window_is_used() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([Turn {
            prompt_tokens: 1000,
            completion_tokens: 50,
            ..says("hi")
        }]);
        let mut events = Vec::new();
        let mut agent = fixture.agent(&model);
        agent
            .send("hi", |event| events.push(event), || None)
            .await
            .unwrap();
        let usage = ContextUsage {
            tokens: 1050,
            window: Some(WINDOW),
        };
        assert_eq!(events, [Event::ContextUsed(usage)]);
    }

    #[tokio::test]
    async fn a_full_context_is_summarized_and_the_work_continues() {
        let fixture = Fixture::new();
        let nearly_full = |mut turn: Turn| {
            turn.prompt_tokens = WINDOW * 9 / 10;
            turn
        };
        let model = ScriptedModel::new([
            calls(
                "shell",
                r#"{"command":"echo first-output","timeout_seconds":20}"#,
            ),
            nearly_full(calls(
                "shell",
                r#"{"command":"echo second-output","timeout_seconds":20}"#,
            )),
            says("the note"),
            says("done"),
        ]);
        let long_prompt = format!("goal {}", "x".repeat(WINDOW as usize));
        let mut events = Vec::new();
        let stop = fixture
            .agent(&model)
            .send(&long_prompt, |event| events.push(event), || None)
            .await
            .unwrap();

        assert_eq!(stop, StopReason::Finished);
        assert!(events.contains(&Event::Summarized("the note".into())));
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
        assert_eq!(fixture.agent(&model).session.context()[..4], continued[..4]);
    }

    #[tokio::test]
    async fn unusable_summaries_are_retried_and_never_saved() {
        let full = || Turn {
            prompt_tokens: WINDOW,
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
        let mut agent = fixture.agent(&usable);
        agent.send("go", |_| {}, || None).await.unwrap();
        assert!(format!("{:?}", agent.session.context()).contains("note"));

        let fixture = Fixture::new();
        let unusable = ScriptedModel::new([full(), says(""), says(""), says("")]);
        let mut agent = fixture.agent(&unusable);
        let result = agent.send("go", |_| {}, || None).await;
        assert!(matches!(result, Err(AgentError::NoSummary)));
        assert_eq!(agent.session.context(), agent.session.messages());
    }

    #[tokio::test]
    async fn an_answer_cut_off_by_a_full_window_is_asked_for_again() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([
            calls("unknown", "{}"),
            Turn {
                prompt_tokens: WINDOW,
                ..cut_off(says("half an ans"))
            },
            says("note"),
            says("whole answer"),
        ]);
        let mut agent = fixture.agent(&model);
        let stop = agent.send("go", |_| {}, || None).await.unwrap();
        assert_eq!(stop, StopReason::Finished);
        let log = format!("{:?}", agent.session.messages());
        assert!(log.contains("whole answer") && !log.contains("half an ans"));
    }

    #[tokio::test]
    async fn an_answer_cut_off_for_another_reason_stops() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([cut_off(says("half"))]);
        let stop = fixture
            .agent(&model)
            .send("go", |_| {}, || None)
            .await
            .unwrap();
        assert_eq!(stop, StopReason::ResponseTooLong);
    }

    #[tokio::test(start_paused = true)]
    async fn server_failures_are_retried_with_growing_delays() {
        let fixture = Fixture::new();
        let failures = (0..8).map(|_| Err(ModelError::Truncated));
        let model = ScriptedModel::with_failures(failures.chain([Ok(says("back"))]));
        let mut delays = Vec::new();
        let stop = fixture
            .agent(&model)
            .send(
                "go",
                |event| {
                    if let Event::Retrying { delay, .. } = event {
                        delays.push(delay.as_secs());
                    }
                },
                || None,
            )
            .await
            .unwrap();
        assert_eq!(stop, StopReason::Finished);
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60]);
    }

    #[tokio::test]
    async fn rejected_requests_are_not_retried() {
        let fixture = Fixture::new();
        let model = ScriptedModel::with_failures([Err(rejected())]);
        let result = fixture.agent(&model).send("go", |_| {}, || None).await;
        assert!(matches!(result, Err(AgentError::Model(_))));
        assert_eq!(model.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn output_limits_grow_with_the_window_and_are_shared_by_parallel_calls() {
        let model = ScriptedModel::new([]);
        let mut agent = Fixture::new().agent(&model);
        for (window, calls, expected) in [
            (200_000, 1, 60_000),
            (200_000, 2, 60_000),
            (200_000, 4, 30_000),
            (32_768, 1, 9_830),
            (200_000, 50, 1_000),
        ] {
            agent.context_window = Some(window);
            assert_eq!(agent.max_output_bytes(calls), expected);
        }
    }

    #[tokio::test]
    async fn the_system_prompt_names_the_project_and_includes_its_instructions() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([says("hi")]);
        fixture
            .agent(&model)
            .send("go", |_| {}, || None)
            .await
            .unwrap();
        let project = fixture.tools.project().display().to_string();
        assert!(matches!(&model.history(0)[0], Message::System { content }
            if content.starts_with(&format!("in {project}")) && content.contains("use tabs")));
    }

    #[tokio::test]
    async fn a_rejected_summary_request_is_retried_with_less_input() {
        let fixture = Fixture::new();
        let full = Turn {
            prompt_tokens: WINDOW * 9 / 10,
            ..calls("shell", r#"{"command":"echo output","timeout_seconds":20}"#)
        };
        let model = ScriptedModel::with_failures([
            Ok(full),
            Err(rejected()),
            Ok(says("the note")),
            Ok(says("done")),
        ]);
        let long_prompt = "x".repeat(WINDOW as usize * 3);
        let stop = fixture
            .agent(&model)
            .send(&long_prompt, |_| {}, || None)
            .await
            .unwrap();

        assert_eq!(stop, StopReason::Finished);
        let size = |request| format!("{:?}", model.history(request)).len();
        assert!(size(2) < size(1));
    }

    #[tokio::test]
    async fn messages_sent_during_work_are_read_before_the_next_step() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([calls("unknown", "{}"), says("done"), says("really done")]);
        let mut waiting = VecDeque::from([
            None,
            Some("wrong file".to_owned()),
            Some("one more thing".to_owned()),
        ]);
        let mut events = Vec::new();
        let stop = fixture
            .agent(&model)
            .send(
                "go",
                |event| events.push(event),
                || waiting.pop_front().flatten(),
            )
            .await
            .unwrap();

        assert_eq!(stop, StopReason::Finished);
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
    async fn unparseable_arguments_are_reported_and_kept_out_of_history() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([calls("shell", r#"{"command":"#), says("sorry")]);
        fixture
            .agent(&model)
            .send("go", |_| {}, || None)
            .await
            .unwrap();

        let history = model.history(1);
        let [
            ..,
            Message::Assistant { tool_calls, .. },
            Message::Tool { content, .. },
        ] = history.as_slice()
        else {
            panic!("unexpected history {history:?}");
        };
        assert_eq!(tool_calls[0].function.unvalidated_arguments, "{}");
        assert!(content.contains("invalid arguments"));
    }

    #[tokio::test]
    async fn a_cancelled_tool_stops_and_is_answered_on_resume() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([
            calls(
                "shell",
                r#"{"command":"sleep 2; touch late.txt","timeout_seconds":20}"#,
            ),
            says("resumed"),
        ]);
        let mut agent = fixture.agent(&model);
        let cancelled = tokio::time::timeout(
            Duration::from_millis(500),
            agent.send("go", |_| {}, || None),
        )
        .await;
        assert!(cancelled.is_err());
        drop(agent);

        let mut resumed = fixture.agent(&model);
        resumed.send("continue", |_| {}, || None).await.unwrap();
        let history = model.history(1);
        let [.., Message::Tool { content, .. }, Message::User { .. }] = history.as_slice() else {
            panic!("unexpected history {history:?}");
        };
        assert_eq!(content, INTERRUPTED);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!fixture.tools.project().join("late.txt").exists());
    }

    #[tokio::test]
    async fn long_tasks_run_until_the_model_is_finished() {
        let fixture = Fixture::new();
        let steps = (0..200).map(|_| calls("unknown", "{}"));
        let model = ScriptedModel::new(steps.chain([says("done")]));
        let stop = fixture
            .agent(&model)
            .send("go", |_| {}, || None)
            .await
            .unwrap();
        assert_eq!(stop, StopReason::Finished);
        assert_eq!(model.requests.lock().unwrap().len(), 201);
    }
}
