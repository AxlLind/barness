pub mod edit;
pub mod files;
pub mod question;
pub mod read;
pub mod shell;
pub mod stop_command;
pub mod subagent;

use std::io;
use std::path::Path;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::commands::{Exit, RunningCommand};
use crate::model::{FunctionCall, ToolSpec};
use crate::sandbox::{Access, Sandbox, ServerAccess};

const INSTRUCTIONS_FILE: &str = "AGENTS.md";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub ending: Ending,
    pub took: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ending {
    Succeeded,
    Failed,
    Exited(Exit),
}

impl From<&io::Result<Exit>> for Ending {
    fn from(exit: &io::Result<Exit>) -> Self {
        exit.as_ref()
            .map_or(Self::Failed, |exit| Self::Exited(*exit))
    }
}

impl Ending {
    pub fn is_error(self) -> bool {
        !matches!(
            self,
            Self::Succeeded | Self::Exited(Exit::Code(0) | Exit::Stopped)
        )
    }
}

pub enum Started {
    Done(ToolOutput),
    Foreground(RunningCommand),
    Background(RunningCommand),
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("this agent has read-only access, so it cannot edit files")]
    ReadOnly,
    #[error("unknown tool {0}")]
    UnknownTool(String),
    #[error("invalid arguments: {0}")]
    Arguments(#[from] serde_json::Error),
    #[error("cannot open the directory: {0}")]
    Folder(io::Error),
    #[error("{path}: {source}")]
    File { path: String, source: io::Error },
    #[error("{0} is not a regular file")]
    NotAFile(String),
    #[error("{0} is too large; use shell to look at parts of it")]
    TooLarge(String),
    #[error("{0} is not UTF-8 text; use shell tools such as xxd or strings")]
    Binary(String),
    #[error("{path} has only {lines} lines")]
    PastEnd { path: String, lines: usize },
    #[error("{0} already exists; old_text may only be empty when creating a new file")]
    AlreadyExists(String),
    #[error("old_text was not found in {0}; read the file and copy the text exactly")]
    NoMatch(String),
    #[error("old_text occurs {count} times in {path}; include more surrounding text")]
    ManyMatches { path: String, count: usize },
    #[error("could not start the sandbox: {0}")]
    Sandbox(io::Error),
}

pub enum Call {
    Sandbox(SandboxCall),
    Question(question::Arguments),
    StopCommand(stop_command::Arguments),
    Subagent(subagent::Arguments),
}

pub enum SandboxCall {
    Read(read::Arguments),
    Edit(edit::Arguments),
    Shell(shell::Arguments),
}

impl Call {
    pub fn parse(
        call: &FunctionCall,
        access: Access,
        is_subagent: bool,
    ) -> Result<Self, ToolError> {
        let arguments = &call.unvalidated_arguments;
        Ok(match call.name.as_str() {
            read::NAME => Self::Sandbox(SandboxCall::Read(parse(arguments)?)),
            shell::NAME => Self::Sandbox(SandboxCall::Shell(parse(arguments)?)),
            stop_command::NAME => Self::StopCommand(parse(arguments)?),
            edit::NAME if access == Access::ReadOnly => return Err(ToolError::ReadOnly),
            edit::NAME => Self::Sandbox(SandboxCall::Edit(parse(arguments)?)),
            subagent::NAME if !is_subagent => Self::Subagent(parse(arguments)?),
            question::NAME if !is_subagent => Self::Question(parse(arguments)?),
            name => return Err(ToolError::UnknownTool(name.into())),
        })
    }
}

fn parse<T: DeserializeOwned>(arguments: &str) -> Result<T, ToolError> {
    Ok(serde_json::from_str(arguments)?)
}

pub fn specs(access: Access, is_subagent: bool) -> Vec<ToolSpec> {
    let mut specs = vec![
        read::tool_spec(),
        shell::tool_spec(access),
        stop_command::tool_spec(),
    ];
    if access == Access::Full {
        specs.push(edit::tool_spec());
    }
    if !is_subagent {
        specs.extend([subagent::tool_spec(), question::tool_spec()]);
    }
    specs
}

#[derive(Debug, Clone)]
pub struct Tools {
    sandbox: Sandbox,
}

impl Tools {
    pub fn new(sandbox: Sandbox) -> Self {
        Self { sandbox }
    }

    pub fn with_server(&self, server: ServerAccess) -> Self {
        Self::new(self.sandbox.clone().with_server(server))
    }

    pub fn for_session(&self, session: i64) -> Self {
        Self::new(self.sandbox.for_session(session))
    }

    pub fn read_only(&self) -> Self {
        Self::new(self.sandbox.clone().read_only())
    }

    pub fn access(&self) -> Access {
        self.sandbox.access()
    }

    pub fn project(&self) -> &Path {
        self.sandbox.project()
    }

    pub fn project_instructions(&self, start: &Path) -> Result<Option<String>, ToolError> {
        let mut folders: Vec<&Path> = start
            .ancestors()
            .take_while(|folder| folder.starts_with(self.project()))
            .collect();
        folders.reverse();
        let mut instructions = Vec::new();
        for folder in folders {
            let path = folder.join(INSTRUCTIONS_FILE);
            if path.symlink_metadata().is_err() {
                continue;
            }
            let shown = path.strip_prefix(self.project()).unwrap_or(&path);
            let shown = shown.display().to_string();
            let text = files::read_text(self.project(), &shown)?;
            instructions.push(format!("From {shown}:\n\n{text}"));
        }
        Ok((!instructions.is_empty()).then(|| instructions.join("\n\n")))
    }

    pub fn start(&self, call: SandboxCall, max_output_bytes: usize) -> Started {
        let result = match call {
            SandboxCall::Read(call) => call.run(self, max_output_bytes).map(Started::Done),
            SandboxCall::Edit(call) => call.run(self).map(Started::Done),
            SandboxCall::Shell(call) => call.start(self, max_output_bytes),
        };
        result.unwrap_or_else(|error| Started::Done(failure(error)))
    }
}

fn spec(name: &str, description: &str, properties: Value) -> ToolSpec {
    let required: Vec<String> = properties
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.keys().cloned())
        .collect();
    ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters_schema: json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        }),
    }
}

pub fn success(content: String) -> ToolOutput {
    ToolOutput {
        content,
        ending: Ending::Succeeded,
        took: None,
    }
}

pub fn failure(error: impl std::fmt::Display) -> ToolOutput {
    ToolOutput {
        content: format!("error: {error}"),
        ending: Ending::Failed,
        took: None,
    }
}

#[cfg(test)]
mod tests {
    use super::shell::{still_running, wait_in_foreground};
    use super::*;
    use crate::config::SandboxConfig;
    use std::fs;
    use std::os::unix::fs::symlink;

    pub fn fixture() -> (tempfile::TempDir, Tools) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(home.join("project")).unwrap();
        fs::write(home.join("secret"), "secret").unwrap();
        let sandbox = Sandbox::new(&home.join("project"), &home, SandboxConfig::default()).unwrap();
        (root, Tools::new(sandbox))
    }

    pub async fn call(tools: &Tools, name: &str, arguments: Value) -> ToolOutput {
        let call = FunctionCall {
            name: name.into(),
            unvalidated_arguments: arguments.to_string(),
        };
        let started = match Call::parse(&call, tools.access(), true) {
            Ok(Call::Sandbox(call)) => tools.start(call, 12_000),
            Ok(_) => panic!("{name} needs an agent"),
            Err(error) => Started::Done(failure(error)),
        };
        match started {
            Started::Done(output) => output,
            Started::Foreground(command) => wait_in_foreground(command).await.0,
            Started::Background(command) => still_running(&command),
        }
    }

    pub fn edit(path: &str, old_text: &str, new_text: &str) -> Value {
        json!({ "path": path, "old_text": old_text, "new_text": new_text })
    }

    #[tokio::test]
    async fn read_only_tools_cannot_change_the_project() {
        let (_root, tools) = fixture();
        let file = tools.project().join("a.txt");
        fs::write(&file, "x").unwrap();
        let tools = tools.read_only();
        let names: Vec<String> = specs(tools.access(), true)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert_eq!(names, ["read", "shell", "stop_command"]);

        for arguments in [edit("a.txt", "x", "y"), edit("new.txt", "", "y")] {
            assert!(call(&tools, "edit", arguments).await.ending.is_error());
        }
        let command = "cat a.txt; echo y > /tmp/b && cat /tmp/b; echo y > a.txt";
        let arguments = json!({ "command": command, "background": false });
        let output = call(&tools, "shell", arguments).await;
        assert!(
            output.ending.is_error() && output.content.starts_with("xy\n"),
            "{output:?}"
        );
        assert_eq!(fs::read_to_string(file).unwrap(), "x");
        assert!(!tools.project().join("new.txt").exists());
    }

    #[test]
    fn project_instructions_are_read_from_the_root_down_and_stay_inside_the_project() {
        let (_root, tools) = fixture();
        let start = tools.project().join("src/deep");
        fs::create_dir_all(&start).unwrap();
        assert_eq!(tools.project_instructions(&start).unwrap(), None);
        fs::write(tools.project().join("AGENTS.md"), "use tabs").unwrap();
        fs::write(start.join("AGENTS.md"), "use spaces").unwrap();
        assert_eq!(
            tools.project_instructions(&start).unwrap().unwrap(),
            "From AGENTS.md:\n\nuse tabs\n\nFrom src/deep/AGENTS.md:\n\nuse spaces"
        );
        let outside = tools.project().parent().unwrap().join("secret");
        symlink(outside, tools.project().join("src/AGENTS.md")).unwrap();
        assert!(matches!(
            tools.project_instructions(&start),
            Err(ToolError::File { .. })
        ));
    }

    #[tokio::test]
    async fn bad_calls_become_errors_for_the_model() {
        let (_root, tools) = fixture();
        fs::write(tools.project().join("binary"), [0xff, 0xfe]).unwrap();
        for (name, arguments) in [
            ("fly", json!({})),
            ("read", json!({ "file": "a" })),
            ("read", json!({ "path": "binary", "start_line": 1 })),
            ("read", json!({ "path": ".", "start_line": 1 })),
            ("read", json!({ "path": "missing", "start_line": 1 })),
        ] {
            let output = call(&tools, name, arguments).await;
            assert!(output.ending.is_error(), "{output:?}");
            assert!(output.content.starts_with("error: "), "{output:?}");
        }
    }

    #[test]
    fn only_the_main_agent_can_start_subagents() {
        let call = FunctionCall {
            name: subagent::NAME.into(),
            unvalidated_arguments: r#"{"type":"explore","description":"a","prompt":"b"}"#.into(),
        };
        let parsed = |is_subagent| Call::parse(&call, Access::Full, is_subagent);
        assert!(matches!(parsed(false), Ok(Call::Subagent(_))));
        assert!(matches!(parsed(true), Err(ToolError::UnknownTool(_))));
    }
}
