use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::sse::SseDecoder;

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
    },
    Tool {
        tool_call_id: String,
        content: String,
    },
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

    pub fn tool_result(call: &ToolCall, content: impl Into<String>) -> Self {
        Self::Tool {
            tool_call_id: call.id.clone(),
            content: content.into(),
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
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
    pub temperature: f32,
    pub thinking: bool,
}

#[derive(Debug, Clone, PartialEq)]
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
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
}

impl Turn {
    pub fn to_message(&self) -> Message {
        Message::Assistant {
            content: self.text.clone(),
            reasoning: (!self.reasoning.is_empty()).then(|| self.reasoning.clone()),
            tool_calls: self.tool_calls.clone(),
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
}

#[derive(Debug, Clone)]
pub struct ModelClient {
    http: reqwest::Client,
    base_url: String,
    model: String,
}

impl ModelClient {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Result<Self, ModelError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            model: model.into(),
        })
    }

    pub async fn stream(
        &self,
        request: &Request,
        mut on_delta: impl FnMut(Delta),
    ) -> Result<Turn, ModelError> {
        let mut response = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .json(&self.body(request))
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

    fn body(&self, request: &Request) -> Value {
        let mut body = json!({
            "model": self.model,
            "messages": request.messages,
            "max_tokens": request.max_tokens,
            "temperature": request.temperature,
            "stream": true,
            "stream_options": { "include_usage": true },
            "chat_template_kwargs": { "enable_thinking": request.thinking },
        });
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
            self.prompt_tokens = usage.prompt_tokens;
            self.completion_tokens = usage.completion_tokens;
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
        assert_eq!((turn.prompt_tokens, turn.completion_tokens), (7, 9));
    }

    #[test]
    fn reports_errors_sent_mid_stream() {
        let result = Turn::default().apply(r#"{"error":{"message":"out of memory"}}"#, &mut |_| {});
        assert!(matches!(result, Err(ModelError::Stream(_))));
    }
}
