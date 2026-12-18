use std::process::ExitCode;
use std::time::{Duration, Instant};

use barness_core::model::{Delta, Message, ModelClient, ModelError, Request, ToolSpec, Turn};
use serde_json::{Value, json};

type Outcome = Result<(), String>;

const SINGLE_TOOL_CASES: [(&str, &str, &str, &str); 12] = [
    ("Read the file src/main.rs", "read", "path", "src/main.rs"),
    (
        "Show me what is in Cargo.toml",
        "read",
        "path",
        "Cargo.toml",
    ),
    (
        "Open docs/setup guide.md",
        "read",
        "path",
        "docs/setup guide.md",
    ),
    ("Read /etc/hostname", "read", "path", "/etc/hostname"),
    ("Run `cargo test`", "shell", "command", "cargo test"),
    (
        "Run `git status --short`",
        "shell",
        "command",
        "git status --short",
    ),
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
        "In src/lib.rs replace the text `foo()` with `bar()`",
        "edit",
        "new_text",
        "bar()",
    ),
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
];

fn tools() -> Vec<ToolSpec> {
    let tool = |name: &str, description: &str, fields: &[&str]| ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters_schema: json!({
            "type": "object",
            "properties": fields
                .iter()
                .map(|field| (field.to_string(), json!({ "type": "string" })))
                .collect::<serde_json::Map<_, _>>(),
            "required": fields,
            "additionalProperties": false,
        }),
    };
    vec![
        tool("read", "Read a file.", &["path"]),
        tool("shell", "Run a shell command.", &["command"]),
        tool(
            "edit",
            "Replace exact text in a file.",
            &["path", "old_text", "new_text"],
        ),
    ]
}

fn request(prompt: &str, tools: Vec<ToolSpec>) -> Request {
    Request {
        messages: vec![
            Message::system("You are a coding agent. Use the tools when they are needed."),
            Message::user(prompt),
        ],
        tools,
        max_tokens: Some(1024),
        thinking: false,
    }
}

fn arguments(turn: &Turn, index: usize) -> Result<Value, String> {
    let call = turn
        .tool_calls
        .get(index)
        .ok_or_else(|| format!("no tool call {index}, text was {:?}", turn.text))?;
    serde_json::from_str(&call.function.unvalidated_arguments).map_err(|error| {
        format!(
            "invalid JSON {:?}: {error}",
            call.function.unvalidated_arguments
        )
    })
}

fn ensure(condition: bool, failure: impl Into<String>) -> Outcome {
    if condition {
        Ok(())
    } else {
        Err(failure.into())
    }
}

async fn send(client: &ModelClient, request: &Request) -> Result<Turn, String> {
    client
        .stream(request, |_| {})
        .await
        .map_err(|error| error.to_string())
}

async fn single_tool(
    client: &ModelClient,
    (prompt, tool, field, expected): (&str, &str, &str, &str),
) -> Outcome {
    let turn = send(client, &request(prompt, tools())).await?;
    let arguments = arguments(&turn, 0)?;
    ensure(
        turn.tool_calls.len() == 1
            && turn.tool_calls[0].function.name == tool
            && arguments[field] == expected,
        format!("got {:?}", turn.tool_calls),
    )
}

async fn text_streams_incrementally(client: &ModelClient) -> Outcome {
    let mut pieces = Vec::new();
    let turn = client
        .stream(&request("Count from 1 to 20.", vec![]), |delta| {
            if let Delta::Text(text) = delta {
                pieces.push(text);
            }
        })
        .await
        .map_err(|error| error.to_string())?;
    ensure(
        pieces.len() > 5 && pieces.concat() == turn.text && turn.completion_tokens > 0,
        format!("{} pieces, {turn:?}", pieces.len()),
    )
}

async fn reasoning_is_separate(client: &ModelClient) -> Outcome {
    let mut request = request("What is 17 * 23?", vec![]);
    request.thinking = true;
    request.max_tokens = Some(4096);
    let turn = send(client, &request).await?;
    ensure(
        !turn.reasoning.is_empty() && turn.text.contains("391") && !turn.text.contains("think>"),
        format!("{turn:?}"),
    )
}

async fn greeting_uses_no_tool(client: &ModelClient) -> Outcome {
    let turn = send(client, &request("Say hello.", tools())).await?;
    ensure(
        turn.tool_calls.is_empty() && !turn.text.is_empty(),
        format!("{turn:?}"),
    )
}

async fn two_files_make_two_calls(client: &ModelClient) -> Outcome {
    let prompt = "Read both a.txt and b.txt. Make both calls at once.";
    let turn = send(client, &request(prompt, tools())).await?;
    let paths = [
        arguments(&turn, 0)?["path"].clone(),
        arguments(&turn, 1)?["path"].clone(),
    ];
    ensure(
        paths == ["a.txt", "b.txt"] && turn.tool_calls[0].id != turn.tool_calls[1].id,
        format!("{:?}", turn.tool_calls),
    )
}

async fn tool_result_is_used(client: &ModelClient) -> Outcome {
    let mut request = request("What is the port in config.toml?", tools());
    let first = send(client, &request).await?;
    let call = first
        .tool_calls
        .first()
        .ok_or_else(|| format!("no tool call: {first:?}"))?;
    request.messages.push(first.to_message());
    request
        .messages
        .push(Message::tool_result(call, "port = 48213"));
    let second = send(client, &request).await?;
    ensure(second.text.contains("48213"), format!("{second:?}"))
}

async fn tool_error_is_handled(client: &ModelClient) -> Outcome {
    let mut request = request("Read confg.toml and tell me the port.", tools());
    let first = send(client, &request).await?;
    let call = first
        .tool_calls
        .first()
        .ok_or_else(|| format!("no tool call: {first:?}"))?;
    request.messages.push(first.to_message());
    request
        .messages
        .push(Message::tool_result(call, "error: no such file"));
    let second = send(client, &request).await?;
    ensure(
        !second.text.is_empty() || !second.tool_calls.is_empty(),
        format!("{second:?}"),
    )
}

async fn cancelling_leaves_server_usable(client: &ModelClient) -> Outcome {
    let mut long = request("Write a very long story about a lighthouse.", vec![]);
    long.max_tokens = Some(8192);
    let cancelled = tokio::time::timeout(Duration::from_secs(1), send(client, &long)).await;
    ensure(cancelled.is_err(), "the request finished before the cancel")?;
    let started = Instant::now();
    let turn = send(client, &request("Say hello.", vec![])).await?;
    ensure(
        !turn.text.is_empty() && started.elapsed() < Duration::from_secs(10),
        format!("took {:?}", started.elapsed()),
    )
}

async fn oversized_prompt_is_rejected(client: &ModelClient) -> Outcome {
    let result = client
        .stream(&request(&"word ".repeat(60_000), vec![]), |_| {})
        .await;
    ensure(
        matches!(result, Err(ModelError::Status { status: 400, .. })),
        format!("{result:?}"),
    )
}

#[tokio::main]
async fn main() -> Result<ExitCode, ModelError> {
    let base_url =
        std::env::var("BARNESS_BASE_URL").unwrap_or_else(|_| "http://127.0.0.1:8000/v1".into());
    let model = std::env::var("BARNESS_MODEL").unwrap_or_else(|_| "qwen3.5-4b".into());
    let client = ModelClient::new(base_url, model)?.with_temperature(Some(0.0));
    let mut results: Vec<(String, Outcome)> = Vec::new();

    for case in SINGLE_TOOL_CASES {
        results.push((case.0.into(), single_tool(&client, case).await));
    }
    macro_rules! check {
        ($($case:ident),* $(,)?) => {
            $(results.push((stringify!($case).into(), $case(&client).await));)*
        };
    }
    check!(
        text_streams_incrementally,
        reasoning_is_separate,
        greeting_uses_no_tool,
        two_files_make_two_calls,
        tool_result_is_used,
        tool_error_is_handled,
        cancelling_leaves_server_usable,
        oversized_prompt_is_rejected,
    );

    for (name, outcome) in &results {
        match outcome {
            Ok(()) => println!("pass  {name}"),
            Err(failure) => println!("FAIL  {name}\n      {failure}"),
        }
    }
    let passed = results
        .iter()
        .filter(|(_, outcome)| outcome.is_ok())
        .count();
    println!("{passed}/{} passed", results.len());
    Ok(if passed == results.len() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
