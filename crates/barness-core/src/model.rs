use std::time::Duration;

use reqwest::{Method, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config::{ApiKey, ModelConfig};
use crate::mode::{Mode, NeedsInput};
use crate::sse::SseDecoder;
use crate::tools::{Ending, ToolOutput};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const SILENCE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_tokens: Option<u32>,
    },
    Tool {
        tool_call_id: String,
        content: String,
        ending: Ending,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        took: Option<Duration>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background_command: Option<u64>,
    },
    Report {
        session: i64,
        description: String,
        content: String,
        problem: Option<String>,
    },
    CommandEnded {
        command: u64,
        content: String,
        ending: Ending,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        took: Option<Duration>,
    },
    ModeChanged {
        mode: Mode,
    },
    ModelChanged {
        model: String,
    },
    SkillChosen {
        name: String,
        file: Option<String>,
    },
    SessionNeedsInput(NeedsInput),
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self::System {
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::User {
            content: content.into(),
        }
    }

    pub fn tool_result(
        call: &ToolCall,
        output: ToolOutput,
        background_command: Option<u64>,
    ) -> Self {
        Self::Tool {
            tool_call_id: call.id.clone(),
            content: output.content,
            ending: output.ending,
            took: output.took,
            background_command,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    #[serde(rename = "arguments")]
    pub unvalidated_arguments: String,
}

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters_schema: Value,
}

#[derive(Debug, Clone)]
pub struct Request {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Delta {
    Text(String),
    Reasoning(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Turn {
    pub text: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: String,
    pub context_tokens: Option<u32>,
}

impl Turn {
    pub fn to_message(&self) -> Message {
        Message::Assistant {
            content: self.text.clone(),
            reasoning: (!self.reasoning.is_empty()).then(|| self.reasoning.clone()),
            tool_calls: self.tool_calls.clone(),
            context_tokens: self.context_tokens,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("request to the model server failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("model server returned {status}: {body}")]
    Status { status: u16, body: String },
    #[error("model server sent an error mid-stream: {0}")]
    Stream(String),
    #[error("could not parse a stream event: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("the stream ended before the response was complete")]
    Truncated,
    #[error("config.toml had no model named {0} when this session was opened")]
    Unknown(String),
}

impl ModelError {
    pub fn is_transient(&self) -> bool {
        let is_temporary = |status: u16| matches!(status, 408 | 429 | 500..);
        match self {
            Self::Http(error) => match error.status() {
                Some(status) => is_temporary(status.as_u16()),
                None => !error.is_builder(),
            },
            Self::Status { status, .. } => is_temporary(*status),
            Self::Stream(_) | Self::Truncated => true,
            Self::Parse(_) | Self::Unknown(_) => false,
        }
    }
}

pub trait Model: Clone + Send + Sync + 'static {
    fn respond(
        &self,
        request: &Request,
        on_delta: impl FnMut(Delta) + Send,
    ) -> impl Future<Output = Result<Turn, ModelError>> + Send;

    fn context_window(
        &self,
        model: &str,
    ) -> impl Future<Output = Result<Option<u32>, ModelError>> + Send;
}

#[derive(Debug, Clone)]
pub struct ModelClient {
    http: reqwest::Client,
    models: Vec<ModelConfig>,
}

impl ModelClient {
    pub fn new(models: Vec<ModelConfig>) -> Result<Self, ModelError> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(SILENCE_TIMEOUT)
            .tcp_keepalive(KEEPALIVE_INTERVAL)
            .build()?;
        Ok(Self { http, models })
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.models.iter().map(|model| model.name.as_str())
    }

    fn find(&self, name: &str) -> Result<&ModelConfig, ModelError> {
        self.models
            .iter()
            .find(|model| model.name == name)
            .ok_or_else(|| ModelError::Unknown(name.into()))
    }

    fn request(&self, method: Method, model: &ModelConfig, endpoint: &str) -> RequestBuilder {
        let url = format!("{}/{endpoint}", model.base_url.trim_end_matches('/'));
        let request = self.http.request(method, url);
        match &model.api_key {
            Some(ApiKey(key)) => request.bearer_auth(key),
            None => request,
        }
    }
}

impl ModelConfig {
    fn id(&self) -> &str {
        self.id.as_ref().unwrap_or(&self.name)
    }

    fn body(&self, request: &Request) -> Value {
        let mut body = json!({
            "model": self.id(),
            "messages": request.messages.iter().filter_map(wire_message).collect::<Vec<_>>(),
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if let Some(temperature) = self.temperature {
            body["temperature"] = temperature.into();
        }
        if !request.tools.is_empty() {
            body["tools"] = request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters_schema,
                            "strict": true,
                        },
                    })
                })
                .collect();
        }
        body
    }
}

fn wire_message(message: &Message) -> Option<Value> {
    let wire = match message {
        Message::ModelChanged { .. } => return None,
        Message::Report {
            session, content, ..
        } => json!(Message::user(format!(
            "Report from subagent {session}, not written by the user:\n\n{content}"
        ))),
        Message::SessionNeedsInput(needs_input) => json!(Message::user(needs_input.note())),
        Message::CommandEnded {
            command, content, ..
        } => json!(Message::user(format!(
            "Background command {command} ended. This was not written by the user:\n\n{content}"
        ))),
        Message::ModeChanged { mode } => json!(Message::user(mode.note())),
        Message::SkillChosen { name, file: None } => json!(Message::user(format!(
            "The user chose the skill {name} for their next message, but it was not found. \
             Tell them, and do not guess what it says."
        ))),
        Message::SkillChosen {
            name,
            file: Some(file),
        } => json!(Message::user(format!(
            "The user chose the skill {name} for their next message. Read {file} and follow it. \
             Relative paths in it start at the folder of that file, not at the project."
        ))),
        Message::Tool {
            tool_call_id,
            content,
            ..
        } => json!({ "role": "tool", "tool_call_id": tool_call_id, "content": content }),
        Message::Assistant {
            content,
            reasoning,
            tool_calls,
            ..
        } => json!(Message::Assistant {
            content: content.clone(),
            reasoning: reasoning.clone(),
            tool_calls: tool_calls.iter().map(with_parseable_arguments).collect(),
            context_tokens: None,
        }),
        message => json!(message),
    };
    Some(wire)
}

fn with_parseable_arguments(call: &ToolCall) -> ToolCall {
    let mut call = call.clone();
    let arguments = &mut call.function.unvalidated_arguments;
    if serde_json::from_str::<Map<String, Value>>(arguments).is_err() {
        *arguments = "{}".into();
    }
    call
}

impl Model for ModelClient {
    async fn context_window(&self, model: &str) -> Result<Option<u32>, ModelError> {
        let model = self.find(model)?;
        let listed = async {
            let request = self.request(Method::GET, model, "models");
            let response = request.timeout(LOOKUP_TIMEOUT).send().await?;
            response.error_for_status()?.json::<ModelList>().await
        };
        match listed.await {
            Ok(models) => Ok(models.window_of(model.id())),
            Err(error) if error.is_decode() => Ok(None),
            Err(error) => match ModelError::from(error) {
                error if error.is_transient() => Err(error),
                _ => Ok(None),
            },
        }
    }

    async fn respond(
        &self,
        request: &Request,
        mut on_delta: impl FnMut(Delta) + Send,
    ) -> Result<Turn, ModelError> {
        let model = self.find(&request.model)?;
        let mut response = self
            .request(Method::POST, model, "chat/completions")
            .json(&model.body(request))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(ModelError::Status {
                status: response.status().as_u16(),
                body: response.text().await?,
            });
        }

        let mut decoder = SseDecoder::default();
        let mut turn = Turn::default();
        while let Some(bytes) = response.chunk().await? {
            for data in decoder.push(&bytes) {
                if data == "[DONE]" {
                    return if turn.finish_reason.is_empty() {
                        Err(ModelError::Truncated)
                    } else {
                        Ok(turn)
                    };
                }
                turn.apply(&data, &mut on_delta)?;
            }
        }
        Err(ModelError::Truncated)
    }
}

#[derive(Deserialize)]
struct ModelList {
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
    max_model_len: Option<u32>,
}

impl ModelList {
    fn window_of(&self, model: &str) -> Option<u32> {
        self.data
            .iter()
            .find(|entry| entry.id == model)
            .and_then(|entry| entry.max_model_len)
    }
}

#[derive(Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    usage: Option<Usage>,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct ChunkChoice {
    delta: ChunkDelta,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChunkDelta {
    content: Option<String>,
    reasoning: Option<String>,
    tool_calls: Option<Vec<ToolCallPart>>,
}

#[derive(Deserialize)]
struct ToolCallPart {
    index: usize,
    id: Option<String>,
    function: Option<FunctionPart>,
}

#[derive(Deserialize)]
struct FunctionPart {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct Usage {
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
}

impl Turn {
    fn apply(&mut self, data: &str, on_delta: &mut impl FnMut(Delta)) -> Result<(), ModelError> {
        let chunk: Chunk = serde_json::from_str(data)?;
        if let Some(error) = chunk.error {
            return Err(ModelError::Stream(error.to_string()));
        }
        if let Some(usage) = chunk.usage {
            self.context_tokens = Some(usage.prompt_tokens + usage.completion_tokens);
        }
        for choice in chunk.choices {
            if let Some(text) = choice.delta.reasoning.filter(|text| !text.is_empty()) {
                self.reasoning.push_str(&text);
                on_delta(Delta::Reasoning(text));
            }
            if let Some(text) = choice.delta.content.filter(|text| !text.is_empty()) {
                self.text.push_str(&text);
                on_delta(Delta::Text(text));
            }
            for part in choice.delta.tool_calls.unwrap_or_default() {
                self.apply_tool_call(part)?;
            }
            if let Some(reason) = choice.finish_reason {
                self.finish_reason = reason;
            }
        }
        Ok(())
    }

    fn apply_tool_call(&mut self, part: ToolCallPart) -> Result<(), ModelError> {
        if part.index > self.tool_calls.len() {
            return Err(ModelError::Stream(format!(
                "tool call {} arrived out of order",
                part.index
            )));
        }
        if part.index == self.tool_calls.len() {
            self.tool_calls.push(ToolCall {
                id: String::new(),
                kind: "function".into(),
                function: FunctionCall {
                    name: String::new(),
                    unvalidated_arguments: String::new(),
                },
            });
        }
        let call = &mut self.tool_calls[part.index];
        if let Some(id) = part.id {
            call.id = id;
        }
        if let Some(function) = part.function {
            call.function
                .name
                .push_str(&function.name.unwrap_or_default());
            call.function
                .unvalidated_arguments
                .push_str(&function.arguments.unwrap_or_default());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Outcome;
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};
    use std::thread;

    #[test]
    fn assembles_reasoning_text_and_split_tool_calls() {
        let mut turn = Turn::default();
        let mut deltas = Vec::new();
        for data in [
            r#"{"choices":[{"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"hmm"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"content":"Reading."},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"read","arguments":""}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"x\"}"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"b","function":{"name":"shell","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":9}}"#,
        ] {
            turn.apply(data, &mut |delta| deltas.push(delta)).unwrap();
        }

        assert_eq!(
            deltas,
            [
                Delta::Reasoning("hmm".into()),
                Delta::Text("Reading.".into())
            ]
        );
        assert_eq!(turn.tool_calls.len(), 2);
        assert_eq!(turn.tool_calls[0].id, "a");
        assert_eq!(
            turn.tool_calls[0].function.unvalidated_arguments,
            r#"{"path":"x"}"#
        );
        assert_eq!(turn.tool_calls[1].function.name, "shell");
        assert_eq!(turn.finish_reason, "tool_calls");
        assert_eq!(turn.context_tokens, Some(16));
    }

    #[test]
    fn unparseable_arguments_are_replaced_only_when_sent() {
        for (arguments, expected) in [(r#"{"command":"#, "{}"), (r#"{"a":1}"#, r#"{"a":1}"#)] {
            let turn = Turn {
                context_tokens: Some(16),
                tool_calls: vec![ToolCall {
                    id: "a".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "shell".into(),
                        unvalidated_arguments: arguments.into(),
                    },
                }],
                ..Turn::default()
            };
            let sent = wire_message(&turn.to_message()).unwrap();
            assert_eq!(sent["role"], "assistant");
            assert_eq!(sent["tool_calls"][0]["function"]["arguments"], expected);
            assert!(sent.get("context_tokens").is_none());
        }
    }

    #[test]
    fn news_is_sent_as_user_messages_that_say_what_happened() {
        let report = Message::Report {
            session: 7,
            description: "look".into(),
            content: "found it".into(),
            problem: None,
        };
        let needs_input = Message::SessionNeedsInput(NeedsInput {
            session: 13,
            project: "/app".into(),
            outcome: Outcome::Failed("no model".into()),
        });
        let plan = Message::ModeChanged { mode: Mode::Plan };
        let build = Message::ModeChanged { mode: Mode::Build };
        let ended = Message::CommandEnded {
            command: 3,
            content: "bye".into(),
            ending: Ending::Succeeded,
            took: None,
        };
        let skill = |name: &str, file: Option<&str>| Message::SkillChosen {
            name: name.into(),
            file: file.map(str::to_owned),
        };
        let found = skill("pdf", Some("/s/SKILL.md"));
        let missing = skill("gone", None);
        for (message, expected) in [
            (report, ["subagent 7, not written by the user", "found it"]),
            (needs_input, ["no model", "not written by the user"]),
            (plan, ["read-only", ""]),
            (build, ["has ended", ""]),
            (
                ended,
                ["Background command 3 ended", "not written by the user"],
            ),
            (found, ["skill pdf", "Read /s/SKILL.md"]),
            (missing, ["skill gone", "not found"]),
        ] {
            let sent = wire_message(&message).unwrap();
            let content = sent["content"].as_str().unwrap();
            assert_eq!(sent["role"], "user");
            assert!(
                expected.iter().all(|part| content.contains(part)),
                "{content}"
            );
        }
    }

    #[test]
    fn the_temperature_is_left_to_the_server_unless_set() {
        let mut model = ModelConfig::default();
        let request = Request {
            model: "a".into(),
            messages: Vec::new(),
            tools: Vec::new(),
        };
        let body = model.body(&request);
        assert!(body.get("temperature").is_none());

        model.temperature = Some(0.5);
        let body = model.body(&request);
        assert_eq!(body["temperature"], 0.5);
    }

    #[test]
    fn a_request_has_the_id_of_its_model_and_no_word_about_changes() {
        let mut model = ModelConfig {
            name: "a".into(),
            ..ModelConfig::default()
        };
        let request = Request {
            model: "a".into(),
            messages: vec![Message::ModelChanged { model: "a".into() }],
            tools: Vec::new(),
        };
        let body = model.body(&request);
        assert_eq!(body["model"], "a");
        assert_eq!(body["messages"], json!([]));
        model.id = Some("org/a".into());
        assert_eq!(model.body(&request)["model"], "org/a");
    }

    #[test]
    fn each_model_is_reached_at_its_own_server_with_its_own_key() {
        let local = ModelConfig::default();
        let hosted = ModelConfig {
            name: "hosted".into(),
            base_url: "https://example.com/v1/".into(),
            api_key: Some(ApiKey("secret".into())),
            ..ModelConfig::default()
        };
        let client = ModelClient::new(vec![local, hosted]).unwrap();
        let request = |name| {
            let model = client.find(name).unwrap();
            client
                .request(Method::GET, model, "models")
                .build()
                .unwrap()
        };
        let hosted = request("hosted");
        assert_eq!(hosted.url().as_str(), "https://example.com/v1/models");
        assert_eq!(hosted.headers()["authorization"], "Bearer secret");
        let local = request(&ModelConfig::default().name);
        assert_eq!(local.url().as_str(), "http://127.0.0.1:8000/v1/models");
        assert!(local.headers().get("authorization").is_none());
        let unknown = client.find("gone").unwrap_err();
        assert!(!unknown.is_transient() && unknown.to_string().contains("gone"));
    }

    fn client_answered_with(status: u16, body: &'static str) -> ModelClient {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]).unwrap();
            let length = body.len();
            let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {length}\r\n\r\n");
            stream.write_all((head + body).as_bytes()).unwrap();
            stream.shutdown(Shutdown::Write).unwrap();
            let _ = stream.read_to_end(&mut Vec::new());
        });
        let model = ModelConfig {
            name: "a".into(),
            base_url: format!("http://{address}"),
            ..ModelConfig::default()
        };
        ModelClient::new(vec![model]).unwrap()
    }

    #[tokio::test]
    async fn only_a_complete_answer_is_accepted() {
        const HALF: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
        const WHOLE: &str =
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";
        for (status, body, expected) in [
            (200, [WHOLE, "data: [DONE]\n\n"], "hi"),
            (200, [WHOLE, ""], "the stream ended before"),
            (200, [HALF, "data: [DONE]\n\n"], "the stream ended before"),
            (503, ["busy", ""], "model server returned 503: busy"),
        ] {
            let client = client_answered_with(status, body.concat().leak());
            let request = Request {
                model: "a".into(),
                messages: Vec::new(),
                tools: Vec::new(),
            };
            let result = match client.respond(&request, |_| {}).await {
                Ok(turn) => turn.text,
                Err(error) => error.to_string(),
            };
            assert!(result.starts_with(expected), "{status} {body:?}: {result}");
        }
    }

    #[tokio::test]
    async fn a_server_that_does_not_list_its_models_has_no_known_window() {
        for (status, body, expected) in [
            (
                200,
                r#"{"data":[{"id":"b","max_model_len":5},{"id":"a","max_model_len":9}]}"#,
                Some(Some(9)),
            ),
            (200, r#"{"data":[{"id":"a"}]}"#, Some(None)),
            (200, r#"["a"]"#, Some(None)),
            (200, "<html>", Some(None)),
            (404, "", Some(None)),
            (401, "", Some(None)),
            (503, "", None),
        ] {
            let client = client_answered_with(status, body);
            let window = client.context_window("a").await;
            assert_eq!(window.ok(), expected, "{status} {body}");
        }
    }

    #[test]
    fn a_tool_result_is_sent_without_what_only_the_interface_needs() {
        let result = Message::Tool {
            tool_call_id: "a".into(),
            content: "done".into(),
            ending: Ending::Succeeded,
            took: Some(Duration::from_secs(1)),
            background_command: Some(1),
        };
        assert_eq!(
            wire_message(&result).unwrap(),
            json!({ "role": "tool", "tool_call_id": "a", "content": "done" })
        );
    }

    #[test]
    fn only_server_side_failures_are_transient() {
        let rejected = |status| ModelError::Status {
            status,
            body: String::new(),
        };
        assert!(rejected(503).is_transient());
        assert!(rejected(429).is_transient());
        assert!(ModelError::Truncated.is_transient());
        assert!(!rejected(400).is_transient());
        assert!(!rejected(404).is_transient());
    }

    #[test]
    fn reports_errors_sent_mid_stream() {
        let result = Turn::default().apply(r#"{"error":{"message":"out of memory"}}"#, &mut |_| {});
        assert!(matches!(result, Err(ModelError::Stream(_))));
    }
}
