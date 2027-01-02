use std::path::Path;
use std::time::{Duration, Instant};

use crate::config::{Config, ModelConfig};
use crate::model::{Delta, Message, Model, ModelClient, ModelError, Request, ToolSpec, Turn};
use crate::sandbox::Access;
use crate::tools;
use serde_json::Value;

fn model() -> ModelConfig {
    let home = std::env::var("HOME").unwrap();
    let config = Config::load(Path::new(&home)).unwrap();
    let is_default = |model: &ModelConfig| model.name == config.default_model;
    config.models.into_iter().find(is_default).unwrap()
}

fn client() -> ModelClient {
    ModelClient::new(vec![ModelConfig {
        temperature: Some(0.0),
        ..model()
    }])
    .unwrap()
}

fn request(prompt: &str, tools: Vec<ToolSpec>) -> Request {
    Request {
        model: model().name,
        messages: vec![
            Message::system("You are a coding agent. Use the tools when they are needed."),
            Message::user(prompt),
        ],
        tools,
    }
}

async fn send(request: &Request) -> Turn {
    client().respond(request, |_| {}).await.unwrap()
}

#[tokio::test]
#[ignore = "needs the model server"]
async fn a_tool_is_called_and_its_result_is_used() {
    let prompt = "What is the port in 'my config.toml'?";
    let mut request = request(prompt, tools::specs(Access::Full, true));
    let first = send(&request).await;
    let [call] = first.tool_calls.as_slice() else {
        panic!("{first:?}");
    };
    let arguments: Value = serde_json::from_str(&call.function.unvalidated_arguments).unwrap();
    assert_eq!(call.function.name, "read");
    assert_eq!(arguments["path"], "my config.toml");

    let output = tools::success("port = 48213".into());
    let result = Message::tool_result(call, output, None);
    request.messages.extend([first.to_message(), result]);
    let answer = send(&request).await;
    assert!(answer.text.contains("48213"), "{answer:?}");
}

#[tokio::test]
#[ignore = "needs the model server"]
async fn text_and_reasoning_stream_separately() {
    let mut pieces = Vec::new();
    let turn = client()
        .respond(&request("Count from 1 to 20.", vec![]), |delta| {
            if let Delta::Text(text) = delta {
                pieces.push(text);
            }
        })
        .await
        .unwrap();
    assert!(pieces.len() > 5 && pieces.concat() == turn.text);
    assert!(!turn.reasoning.is_empty() && !turn.text.contains("think>"));
    assert!(turn.context_tokens > Some(0));
}

#[tokio::test]
#[ignore = "needs the model server"]
async fn cancelling_leaves_the_server_usable() {
    let long = request("Write a very long story about a lighthouse.", vec![]);
    let cancelled = tokio::time::timeout(Duration::from_secs(1), send(&long)).await;
    assert!(cancelled.is_err());
    let started = Instant::now();
    assert!(!send(&request("Say hello.", vec![])).await.text.is_empty());
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
#[ignore = "needs the model server"]
async fn an_oversized_prompt_is_rejected() {
    let long = request(&"word ".repeat(60_000), vec![]);
    let result = client().respond(&long, |_| {}).await;
    assert!(
        matches!(result, Err(ModelError::Status { status: 400, .. })),
        "{result:?}"
    );
}
