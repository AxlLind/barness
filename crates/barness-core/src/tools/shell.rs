use std::io;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use super::{Started, ToolError, ToolOutput, Tools, spec, success};
use crate::commands::{Exit, RunningCommand};
use crate::model::ToolSpec;
use crate::sandbox::{Access, OUTPUT_FOLDER};

pub const NAME: &str = "shell";
const FOREGROUND_WAIT: Duration = Duration::from_secs(120);
const WAIT_FOR_EVERYTHING_STARTED: &str = "trap wait EXIT; ";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arguments {
    command: String,
    background: bool,
}

pub fn tool_spec(access: Access) -> ToolSpec {
    let persistence = match access {
        Access::ReadOnly => {
            "The project is read-only. Write temporary files to /tmp, \
             which is emptied after each command."
        }
        Access::Full => "Only project files persist between commands.",
    };
    spec(
        NAME,
        &format!(
            "Run a bash command in the project directory. Set background to true for \
             servers, listeners, fuzzers, and other work you do not need to wait for. \
             You get its number at once, and a message when it ends, even if you have \
             finished your turn by then, so do not poll. Any command still running after \
             {} seconds also continues in the background. A command ends when everything \
             it started has ended, so starting something with & does not free you from \
             waiting for it. Long output is cut in the middle and saved in full in \
             {OUTPUT_FOLDER}, which you can read and search. {persistence} \
             Make independent tool calls in the same answer: they all run at the same \
             time. When a call depends on another, wait for that result first.",
            FOREGROUND_WAIT.as_secs()
        ),
        json!({
            "command": { "type": "string" },
            "background": { "type": "boolean" },
        }),
    )
}

impl Arguments {
    pub fn start(self, tools: &Tools, max_output_bytes: usize) -> Result<Started, ToolError> {
        let script = format!("{WAIT_FOR_EVERYTHING_STARTED}{}", self.command);
        let command = tools
            .sandbox
            .start(&script, max_output_bytes)
            .map_err(ToolError::Sandbox)?;
        Ok(if self.background {
            Started::Background(command)
        } else {
            Started::Foreground(command)
        })
    }
}

pub async fn wait_in_foreground(
    mut command: RunningCommand,
) -> (ToolOutput, Option<RunningCommand>) {
    match tokio::time::timeout(FOREGROUND_WAIT, command.wait()).await {
        Ok(exit) => {
            let output = command_result(&command, &exit);
            command.remove_file_if_all_was_shown();
            (output, None)
        }
        Err(_) => (still_running(&command), Some(command)),
    }
}

pub fn still_running(command: &RunningCommand) -> ToolOutput {
    let status = format!(
        "[running as background command {}; its output goes to {}]",
        command.number,
        command.output_path()
    );
    success(with_status(command.shown_output(), &status))
}

pub fn command_result(command: &RunningCommand, exit: &io::Result<Exit>) -> ToolOutput {
    let status = match exit {
        Ok(Exit::Code(code)) => format!("[exit code {code}]"),
        Ok(Exit::Signal(signal)) => format!("[killed by signal {signal}]"),
        Ok(Exit::Stopped) => "[stopped on request]".into(),
        Err(error) => format!("[lost track of the command: {error}]"),
    };
    ToolOutput {
        content: with_status(command.shown_output(), &status),
        ending: exit.into(),
        took: command.took(),
    }
}

fn with_status(mut output: String, status: &str) -> String {
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output + status
}

#[cfg(test)]
mod tests {
    use crate::tools::tests::{call, edit, fixture};
    use serde_json::json;

    #[tokio::test]
    async fn a_command_ends_when_everything_it_started_has_ended() {
        let (_root, tools) = fixture();
        let command = "(sleep 0.5; echo second) & echo first; exit 3";
        let arguments = json!({ "command": command, "background": false });
        let output = call(&tools, "shell", arguments).await;
        assert_eq!(output.content, "first\nsecond\n[exit code 3]");
    }

    #[tokio::test]
    async fn shell_reports_the_exit_code() {
        let (_root, tools) = fixture();
        let output = call(
            &tools,
            "shell",
            json!({ "command": "printf hi; exit 2", "background": false }),
        )
        .await;
        assert_eq!(output.content, "hi\n[exit code 2]");
        assert!(output.ending.is_error());
    }

    #[tokio::test]
    async fn saved_output_can_be_read_but_not_changed_or_left() {
        let (_root, tools) = fixture();
        let arguments = json!({ "command": "seq 1 100000", "background": false });
        let output = call(&tools, "shell", arguments).await;
        assert!(output.content.contains("/output/1.txt"), "{output:?}");
        let read = |path: &str| json!({ "path": path, "start_line": 50_000 });
        let page = call(&tools, "read", read("/output/1.txt")).await;
        assert!(page.content.starts_with("50000\n50001\n"), "{page:?}");
        let outside = call(&tools, "read", read("/output/../../../../../secret")).await;
        assert!(outside.ending.is_error(), "{outside:?}");
        let changed = call(&tools, "edit", edit("/output/1.txt", "", "x")).await;
        assert!(changed.ending.is_error(), "{changed:?}");

        let arguments = json!({ "command": "echo short", "background": false });
        call(&tools, "shell", arguments).await;
        assert!(!tools.sandbox.outputs().join("2.txt").exists());
    }
}
