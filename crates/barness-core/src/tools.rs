use std::io;
use std::path::Path;
use std::time::Duration;

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::commands::{Exit, RunningCommand};
use crate::model::{FunctionCall, ToolSpec};
use crate::sandbox::{Access, OUTPUT_FOLDER, Sandbox};

const INSTRUCTIONS_FILE: &str = "AGENTS.md";
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const FOREGROUND_WAIT: Duration = Duration::from_secs(120);
const WAIT_FOR_EVERYTHING_STARTED: &str = "trap wait EXIT; ";
pub(crate) const STOP: &str = "stop";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArguments {
    path: String,
    start_line: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShellArguments {
    command: String,
    background: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StopArguments {
    pub(crate) command: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArguments {
    path: String,
    old_text: String,
    new_text: String,
}

#[derive(Debug, Clone)]
pub struct Tools {
    sandbox: Sandbox,
}

impl Tools {
    pub fn new(sandbox: Sandbox) -> Self {
        Self { sandbox }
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
            let text = self.read_text(&shown)?;
            instructions.push(format!("From {shown}:\n\n{text}"));
        }
        Ok((!instructions.is_empty()).then(|| instructions.join("\n\n")))
    }

    pub fn specs(access: Access) -> Vec<ToolSpec> {
        let persistence = match access {
            Access::ReadOnly => {
                "The project is read-only. Write temporary files to /tmp, \
                 which is emptied after each command."
            }
            Access::Full => "Only project files persist between commands.",
        };
        let text = || json!({ "type": "string" });
        let mut specs = vec![
            spec(
                "read",
                "Read a text file, starting at a line number. Use start_line 1 for the beginning.",
                json!({ "path": text(), "start_line": { "type": "integer", "minimum": 1 } }),
            ),
            spec(
                "shell",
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
                    "command": text(),
                    "background": { "type": "boolean" },
                }),
            ),
            spec(
                STOP,
                "Stop a command that runs in the background. Before you finish, stop those that \
                 nobody needs any more.",
                json!({ "command": { "type": "integer" } }),
            ),
        ];
        if access == Access::Full {
            specs.push(spec(
                "edit",
                "Replace old_text with new_text in a file. old_text must match exactly once. \
                 To create a new file, leave old_text empty.",
                json!({ "path": text(), "old_text": text(), "new_text": text() }),
            ));
        }
        specs
    }

    pub fn start(&self, call: &FunctionCall, max_output_bytes: usize) -> Started {
        let arguments = &call.unvalidated_arguments;
        let result = match call.name.as_str() {
            "shell" => self.shell(arguments, max_output_bytes),
            "read" => self.read(arguments, max_output_bytes).map(Started::Done),
            "edit" if self.access() == Access::ReadOnly => Err(ToolError::ReadOnly),
            "edit" => self.edit(arguments).map(Started::Done),
            name => Err(ToolError::UnknownTool(name.into())),
        };
        result.unwrap_or_else(|error| Started::Done(failure(error)))
    }

    fn read(&self, arguments: &str, max_output_bytes: usize) -> Result<ToolOutput, ToolError> {
        let ReadArguments { path, start_line } = serde_json::from_str(arguments)?;
        let text = match Path::new(&path).strip_prefix(OUTPUT_FOLDER) {
            Ok(file) => read_text_in(&open(self.sandbox.outputs())?, file, &path)?,
            Err(_) => self.read_text(&path)?,
        };
        let lines = text.split_inclusive('\n').count();
        let skipped = start_line.saturating_sub(1);
        if skipped > 0 && skipped >= lines {
            return Err(ToolError::PastEnd { path, lines });
        }

        let mut content = String::new();
        let mut shown = skipped;
        for line in text.split_inclusive('\n').skip(skipped) {
            if content.len() + line.len() > max_output_bytes {
                break;
            }
            content.push_str(line);
            shown += 1;
        }
        if shown == skipped && lines > 0 {
            return Err(ToolError::TooLarge(format!("line {start_line} of {path}")));
        }
        if shown < lines {
            content.push_str(&format!(
                "[lines {start_line}-{shown} of {lines}; continue with start_line {}]",
                shown + 1
            ));
        }
        if content.is_empty() {
            content.push_str("[empty file]");
        }
        Ok(success(content))
    }

    fn shell(&self, arguments: &str, max_output_bytes: usize) -> Result<Started, ToolError> {
        let ShellArguments {
            command,
            background,
        } = serde_json::from_str(arguments)?;
        let script = format!("{WAIT_FOR_EVERYTHING_STARTED}{command}");
        let command = self
            .sandbox
            .start(&script, max_output_bytes)
            .map_err(ToolError::Sandbox)?;
        Ok(if background {
            Started::Background(command)
        } else {
            Started::Foreground(command)
        })
    }

    fn edit(&self, arguments: &str) -> Result<ToolOutput, ToolError> {
        let EditArguments {
            path,
            old_text,
            new_text,
        } = serde_json::from_str(arguments)?;
        let project = self.open()?;
        let file = self.inside(&path);
        let failed = |source| ToolError::File {
            path: path.clone(),
            source,
        };

        if old_text.is_empty() {
            if project.symlink_metadata(file).is_ok() {
                return Err(ToolError::AlreadyExists(path));
            }
            if let Some(parent) = file.parent() {
                project.create_dir_all(parent).map_err(failed)?;
            }
            project.write(file, new_text).map_err(failed)?;
            return Ok(success(format!("created {path}")));
        }

        let text = self.read_text(&path)?;
        match text.matches(&old_text).count() {
            0 => Err(ToolError::NoMatch(path)),
            1 => {
                project
                    .write(file, text.replacen(&old_text, &new_text, 1))
                    .map_err(failed)?;
                Ok(success(format!("edited {path}")))
            }
            count => Err(ToolError::ManyMatches { path, count }),
        }
    }

    fn open(&self) -> Result<Dir, ToolError> {
        open(self.project())
    }

    fn inside<'a>(&self, requested: &'a str) -> &'a Path {
        let path = Path::new(requested);
        path.strip_prefix(self.project()).unwrap_or(path)
    }

    fn read_text(&self, path: &str) -> Result<String, ToolError> {
        read_text_in(&self.open()?, self.inside(path), path)
    }
}

fn open(folder: &Path) -> Result<Dir, ToolError> {
    Dir::open_ambient_dir(folder, ambient_authority()).map_err(ToolError::Folder)
}

fn read_text_in(folder: &Dir, file: &Path, path: &str) -> Result<String, ToolError> {
    let failed = |source| ToolError::File {
        path: path.into(),
        source,
    };
    let metadata = folder.metadata(file).map_err(failed)?;
    if !metadata.is_file() {
        return Err(ToolError::NotAFile(path.into()));
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(ToolError::TooLarge(path.into()));
    }
    String::from_utf8(folder.read(file).map_err(failed)?)
        .map_err(|_| ToolError::Binary(path.into()))
}

pub(crate) async fn wait_in_foreground(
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

pub(crate) fn still_running(command: &RunningCommand) -> ToolOutput {
    let status = format!(
        "[running as background command {}; its output goes to {}]",
        command.number,
        command.output_path()
    );
    success(with_status(command.shown_output(), &status))
}

pub(crate) fn command_result(command: &RunningCommand, exit: &io::Result<Exit>) -> ToolOutput {
    let status = match exit {
        Ok(Exit::Code(code)) => format!("[exit code {code}]"),
        Ok(Exit::Signal(signal)) => format!("[killed by signal {signal}]"),
        Ok(Exit::Stopped) => "[stopped on request]".into(),
        Err(error) => format!("[lost track of the command: {error}]"),
    };
    ToolOutput {
        content: with_status(command.shown_output(), &status),
        is_error: !matches!(exit, Ok(Exit::Code(0) | Exit::Stopped)),
    }
}

fn with_status(mut output: String, status: &str) -> String {
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output + status
}

pub(crate) fn spec(name: &str, description: &str, properties: Value) -> ToolSpec {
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

pub(crate) fn success(content: String) -> ToolOutput {
    ToolOutput {
        content,
        is_error: false,
    }
}

pub(crate) fn failure(error: impl std::fmt::Display) -> ToolOutput {
    ToolOutput {
        content: format!("error: {error}"),
        is_error: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SandboxConfig;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn fixture() -> (tempfile::TempDir, Tools) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir_all(home.join("project")).unwrap();
        fs::write(home.join("secret"), "secret").unwrap();
        let sandbox = Sandbox::new(&home.join("project"), &home, SandboxConfig::default()).unwrap();
        (root, Tools::new(sandbox))
    }

    async fn call(tools: &Tools, name: &str, arguments: Value) -> ToolOutput {
        let call = FunctionCall {
            name: name.into(),
            unvalidated_arguments: arguments.to_string(),
        };
        match tools.start(&call, 12_000) {
            Started::Done(output) => output,
            Started::Foreground(command) => wait_in_foreground(command).await.0,
            Started::Background(command) => still_running(&command),
        }
    }

    fn edit(path: &str, old_text: &str, new_text: &str) -> Value {
        json!({ "path": path, "old_text": old_text, "new_text": new_text })
    }

    #[tokio::test]
    async fn creates_edits_and_reads_a_file() {
        let (_root, tools) = fixture();
        let created = call(&tools, "edit", edit("src/a.txt", "", "one\ntwo\n")).await;
        assert!(!created.is_error, "{created:?}");
        let edited = call(&tools, "edit", edit("src/a.txt", "two", "2")).await;
        assert!(!edited.is_error, "{edited:?}");
        let from_start = json!({ "path": "src/a.txt", "start_line": 1 });
        assert_eq!(call(&tools, "read", from_start).await.content, "one\n2\n");
        let absolute = json!({ "path": tools.project().join("src/a.txt"), "start_line": 2 });
        assert_eq!(call(&tools, "read", absolute).await.content, "2\n");
    }

    #[tokio::test]
    async fn read_only_tools_cannot_change_the_project() {
        let (_root, tools) = fixture();
        let file = tools.project().join("a.txt");
        fs::write(&file, "x").unwrap();
        let tools = tools.read_only();
        let names: Vec<String> = Tools::specs(tools.access())
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert_eq!(names, ["read", "shell", "stop"]);

        for arguments in [edit("a.txt", "x", "y"), edit("new.txt", "", "y")] {
            assert!(call(&tools, "edit", arguments).await.is_error);
        }
        let command = "cat a.txt; echo y > /tmp/b && cat /tmp/b; echo y > a.txt";
        let arguments = json!({ "command": command, "background": false });
        let output = call(&tools, "shell", arguments).await;
        assert!(
            output.is_error && output.content.starts_with("xy\n"),
            "{output:?}"
        );
        assert_eq!(fs::read_to_string(file).unwrap(), "x");
        assert!(!tools.project().join("new.txt").exists());
    }

    #[tokio::test]
    async fn ambiguous_missing_and_overwriting_edits_change_nothing() {
        let (_root, tools) = fixture();
        let file = tools.project().join("a.txt");
        fs::write(&file, "x x").unwrap();
        for (old_text, expected) in [
            ("x", "occurs 2 times"),
            ("y", "was not found"),
            ("", "already exists"),
        ] {
            let output = call(&tools, "edit", edit("a.txt", old_text, "z")).await;
            assert!(output.is_error, "{output:?}");
            assert!(output.content.contains(expected), "{output:?}");
        }
        assert_eq!(fs::read_to_string(file).unwrap(), "x x");
    }

    #[tokio::test]
    async fn paths_cannot_leave_the_project() {
        let (_root, tools) = fixture();
        let home = tools.project().parent().unwrap().to_owned();
        symlink(&home, tools.project().join("link")).unwrap();
        symlink(home.join("planted"), tools.project().join("dangling")).unwrap();
        for path in ["../secret", "link/secret", "/etc/passwd"] {
            let output = call(&tools, "read", json!({ "path": path, "start_line": 1 })).await;
            assert!(output.content.contains("outside"), "{output:?}");
        }
        for path in ["../planted", "link/planted", "dangling", "link/new/planted"] {
            let output = call(&tools, "edit", edit(path, "", "x")).await;
            assert!(output.is_error, "{path}: {output:?}");
        }
        assert!(!home.join("planted").exists());
        assert!(!home.join("new").exists());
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
    async fn saved_output_can_be_read_but_not_changed_or_left() {
        let (_root, tools) = fixture();
        let arguments = json!({ "command": "seq 1 100000", "background": false });
        let output = call(&tools, "shell", arguments).await;
        assert!(output.content.contains("/output/1.txt"), "{output:?}");
        let read = |path: &str| json!({ "path": path, "start_line": 50_000 });
        let page = call(&tools, "read", read("/output/1.txt")).await;
        assert!(page.content.starts_with("50000\n50001\n"), "{page:?}");
        let outside = call(&tools, "read", read("/output/../../../../../secret")).await;
        assert!(outside.is_error, "{outside:?}");
        let changed = call(&tools, "edit", edit("/output/1.txt", "", "x")).await;
        assert!(changed.is_error, "{changed:?}");

        let arguments = json!({ "command": "echo short", "background": false });
        call(&tools, "shell", arguments).await;
        assert!(!tools.sandbox.outputs().join("2.txt").exists());
    }

    #[tokio::test]
    async fn long_files_are_read_in_pages() {
        let (_root, tools) = fixture();
        let text: String = (1..=5000).map(|line| format!("line {line}\n")).collect();
        fs::write(tools.project().join("long.txt"), &text).unwrap();
        let mut start_line = 1;
        let mut collected = String::new();
        loop {
            let arguments = json!({ "path": "long.txt", "start_line": start_line });
            let page = call(&tools, "read", arguments).await;
            assert!(!page.is_error, "{page:?}");
            let Some((body, footer)) = page.content.rsplit_once("[lines ") else {
                collected.push_str(&page.content);
                break;
            };
            collected.push_str(body);
            let next = footer.rsplit_once("start_line ").unwrap().1;
            start_line = next.trim_end_matches(']').parse().unwrap();
        }
        assert_eq!(collected, text);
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
            assert!(output.is_error, "{output:?}");
            assert!(output.content.starts_with("error: "), "{output:?}");
        }
    }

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
        assert!(output.is_error);
    }
}
