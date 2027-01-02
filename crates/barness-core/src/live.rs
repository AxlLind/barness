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

fn with_tools(prompt: &str) -> Request {
    request(prompt, tools::specs(Access::Full, true))
}

async fn send(request: &Request) -> Turn {
    client().respond(request, |_| {}).await.unwrap()
}

fn arguments(turn: &Turn) -> Vec<Value> {
    turn.tool_calls
        .iter()
        .map(|call| serde_json::from_str(&call.function.unvalidated_arguments).unwrap())
        .collect()
}

async fn answer_to_tool_result(prompt: &str, result: &str) -> Turn {
    let mut request = with_tools(prompt);
    let first = send(&request).await;
    request.messages.push(first.to_message());
    for call in &first.tool_calls {
        request.messages.push(Message::tool_result(
            call,
            tools::success(result.into()),
            None,
        ));
    }
    assert!(!first.tool_calls.is_empty(), "{first:?}");
    send(&request).await
}

#[tokio::test]
#[ignore = "needs the model server"]
async fn single_tool_calls_have_exact_arguments() {
    for (prompt, tool, field, expected) in [
        ("Read the file src/main.rs", "read", "path", "src/main.rs"),
        (
            "Open docs/setup guide.md",
            "read",
            "path",
            "docs/setup guide.md",
        ),
        ("Read /etc/hostname", "read", "path", "/etc/hostname"),
        ("Run `cargo test`", "shell", "command", "cargo test"),
        (
            "Run this: grep -rn \"TODO\" src | wc -l",
            "shell",
            "command",
            "grep -rn \"TODO\" src | wc -l",
        ),
        (
            "Run `echo 'it works' > out.txt`",
            "shell",
            "command",
            "echo 'it works' > out.txt",
        ),
        ("Run `printf 'å🦀'`", "shell", "command", "printf 'å🦀'"),
        (
            "In a.py replace the text `x = 1` with `x = \"one\"`",
            "edit",
            "new_text",
            "x = \"one\"",
        ),
        (
            "In b.rs replace the text `a < b` with `a <= b && c`",
            "edit",
            "new_text",
            "a <= b && c",
        ),
    ] {
        let turn = send(&with_tools(prompt)).await;
        assert_eq!(turn.tool_calls.len(), 1, "{prompt}: {turn:?}");
        assert_eq!(turn.tool_calls[0].function.name, tool, "{prompt}");
        assert_eq!(arguments(&turn)[0][field], expected, "{prompt}");
    }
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
async fn greeting_uses_no_tool() {
    let turn = send(&with_tools("Say hello.")).await;
    assert!(
        turn.tool_calls.is_empty() && !turn.text.is_empty(),
        "{turn:?}"
    );
}

#[tokio::test]
#[ignore = "needs the model server"]
async fn two_files_make_two_calls() {
    let turn = send(&with_tools(
        "Read both a.txt and b.txt. Make both calls at once.",
    ))
    .await;
    let paths: Vec<Value> = arguments(&turn)
        .iter()
        .map(|arguments| arguments["path"].clone())
        .collect();
    assert_eq!(paths, ["a.txt", "b.txt"]);
    assert_ne!(turn.tool_calls[0].id, turn.tool_calls[1].id);
}

#[tokio::test]
#[ignore = "needs the model server"]
async fn tool_results_and_errors_are_used() {
    let answer = answer_to_tool_result("What is the port in config.toml?", "port = 48213").await;
    assert!(answer.text.contains("48213"), "{answer:?}");
    let prompt = "Read confg.toml and tell me the port.";
    let answer = answer_to_tool_result(prompt, "error: no such file").await;
    assert!(!answer.text.is_empty() || !answer.tool_calls.is_empty());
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
