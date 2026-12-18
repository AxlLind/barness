use serde_json::{Map, Value};

use crate::model::{Delta, Message, ModelClient, ModelError, Request, ToolCall, Turn};
use crate::session::{Session, SessionError};
use crate::tools::{ToolOutput, Tools};

const SYSTEM_PROMPT: &str = include_str!("system_prompt.md");
const MAX_MODEL_CALLS_PER_PROMPT: usize = 50;
const MAX_TOKENS_PER_RESPONSE: u32 = 8192;
const TEMPERATURE: f32 = 0.6;
const INTERRUPTED: &str = "error: interrupted before this tool finished; its effects are unknown";

pub trait Model {
    fn respond(
        &self,
        request: &Request,
        on_delta: impl FnMut(Delta),
    ) -> impl Future<Output = Result<Turn, ModelError>>;
}

impl Model for ModelClient {
    async fn respond(
        &self,
        request: &Request,
        on_delta: impl FnMut(Delta),
    ) -> Result<Turn, ModelError> {
        self.stream(request, on_delta).await
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Delta(Delta),
    ToolStarted { name: String, arguments: String },
    ToolFinished(ToolOutput),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Finished,
    ResponseTooLong,
    TooManyModelCalls,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Session(#[from] SessionError),
}

pub struct Agent<M> {
    model: M,
    tools: Tools,
    session: Session,
}

impl<M: Model> Agent<M> {
    pub fn new(model: M, tools: Tools, session: Session) -> Self {
        Self {
            model,
            tools,
            session,
        }
    }

    pub async fn send(
        &mut self,
        prompt: &str,
        mut on_event: impl FnMut(Event),
    ) -> Result<StopReason, AgentError> {
        self.prepare_history()?;
        self.session.append(Message::user(prompt))?;

        for _ in 0..MAX_MODEL_CALLS_PER_PROMPT {
            let request = Request {
                messages: self.session.messages().to_vec(),
                tools: self.tools.specs(),
                max_tokens: MAX_TOKENS_PER_RESPONSE,
                temperature: TEMPERATURE,
                thinking: true,
            };
            let turn = self
                .model
                .respond(&request, |delta| on_event(Event::Delta(delta)))
                .await?;
            self.session
                .append(with_parseable_arguments(&turn).to_message())?;

            if turn.tool_calls.is_empty() {
                return Ok(match turn.finish_reason.as_str() {
                    "length" => StopReason::ResponseTooLong,
                    _ => StopReason::Finished,
                });
            }
            for call in turn.tool_calls {
                on_event(Event::ToolStarted {
                    name: call.function.name.clone(),
                    arguments: call.function.unvalidated_arguments.clone(),
                });
                let output = self.tools.run(&call.function).await;
                self.session
                    .append(Message::tool_result(&call, output.content.clone()))?;
                on_event(Event::ToolFinished(output));
            }
        }
        Ok(StopReason::TooManyModelCalls)
    }

    fn prepare_history(&mut self) -> Result<(), SessionError> {
        if self.session.messages().is_empty() {
            let project = self.tools.project().display().to_string();
            let prompt = SYSTEM_PROMPT.replace("{project}", &project);
            self.session.append(Message::system(prompt))?;
        }
        for call in self.session.unanswered_tool_calls() {
            self.session
                .append(Message::tool_result(&call, INTERRUPTED))?;
        }
        Ok(())
    }
}

fn with_parseable_arguments(turn: &Turn) -> Turn {
    let mut turn = turn.clone();
    for ToolCall { function, .. } in &mut turn.tool_calls {
        if serde_json::from_str::<Map<String, Value>>(&function.unvalidated_arguments).is_err() {
            function.unvalidated_arguments = "{}".into();
        }
    }
    turn
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FunctionCall;
    use crate::sandbox::Sandbox;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use std::time::Duration;

    struct ScriptedModel {
        turns: RefCell<VecDeque<Turn>>,
        requests: RefCell<Vec<Request>>,
    }

    impl ScriptedModel {
        fn new(turns: impl IntoIterator<Item = Turn>) -> Self {
            Self {
                turns: RefCell::new(turns.into_iter().collect()),
                requests: RefCell::default(),
            }
        }

        fn history(&self, request: usize) -> Vec<Message> {
            self.requests.borrow()[request].messages.clone()
        }
    }

    impl Model for &ScriptedModel {
        async fn respond(
            &self,
            request: &Request,
            _on_delta: impl FnMut(Delta),
        ) -> Result<Turn, ModelError> {
            self.requests.borrow_mut().push(request.clone());
            self.turns
                .borrow_mut()
                .pop_front()
                .ok_or(ModelError::Truncated)
        }
    }

    fn says(text: &str) -> Turn {
        Turn {
            text: text.into(),
            finish_reason: "stop".into(),
            ..Turn::default()
        }
    }

    fn calls(name: &str, arguments: &str) -> Turn {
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

    struct Fixture {
        root: tempfile::TempDir,
        tools: Tools,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().join("home");
            fs::create_dir_all(home.join("project")).unwrap();
            let sandbox = Sandbox::new(&home.join("project"), &home).unwrap();
            Self {
                root,
                tools: Tools::new(sandbox),
            }
        }

        fn agent<'a>(&self, model: &'a ScriptedModel) -> Agent<&'a ScriptedModel> {
            let database = self.root.path().join("data/barness.db");
            let project = self.tools.project();
            let session = Session::resume_latest(&database, project)
                .unwrap()
                .unwrap_or_else(|| Session::create(&database, project).unwrap());
            Agent::new(model, self.tools.clone(), session)
        }
    }

    #[tokio::test]
    async fn runs_tools_until_the_model_is_finished() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([
            calls("shell", r#"{"command":"echo made > made.txt"}"#),
            says("done"),
        ]);
        let mut events = Vec::new();
        let stop = fixture
            .agent(&model)
            .send("make a file", |event| events.push(event))
            .await
            .unwrap();

        assert_eq!(stop, StopReason::Finished);
        assert!(fixture.tools.project().join("made.txt").exists());
        assert!(matches!(events[0], Event::ToolStarted { .. }));
        assert!(matches!(&events[1], Event::ToolFinished(output) if !output.is_error));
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
    async fn unparseable_arguments_are_reported_and_kept_out_of_history() {
        let fixture = Fixture::new();
        let model = ScriptedModel::new([calls("shell", r#"{"command":"#), says("sorry")]);
        fixture.agent(&model).send("go", |_| {}).await.unwrap();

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
            calls("shell", r#"{"command":"sleep 2; touch late.txt"}"#),
            says("resumed"),
        ]);
        let mut agent = fixture.agent(&model);
        let cancelled =
            tokio::time::timeout(Duration::from_millis(500), agent.send("go", |_| {})).await;
        assert!(cancelled.is_err());
        drop(agent);

        let mut resumed = fixture.agent(&model);
        resumed.send("continue", |_| {}).await.unwrap();
        let history = model.history(1);
        let [.., Message::Tool { content, .. }, Message::User { .. }] = history.as_slice() else {
            panic!("unexpected history {history:?}");
        };
        assert_eq!(content, INTERRUPTED);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!fixture.tools.project().join("late.txt").exists());
    }

    #[tokio::test]
    async fn endless_tool_calls_are_stopped() {
        let fixture = Fixture::new();
        let endless = (0..=MAX_MODEL_CALLS_PER_PROMPT).map(|_| calls("unknown", "{}"));
        let model = ScriptedModel::new(endless);
        let stop = fixture.agent(&model).send("go", |_| {}).await.unwrap();
        assert_eq!(stop, StopReason::TooManyModelCalls);
        assert_eq!(model.requests.borrow().len(), MAX_MODEL_CALLS_PER_PROMPT);
    }
}
