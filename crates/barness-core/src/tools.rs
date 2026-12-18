use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::model::{FunctionCall, ToolSpec};
use crate::sandbox::{Access, Exit, Sandbox};

const INSTRUCTIONS_FILE: &str = "AGENTS.md";
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("this agent has read-only access, so it cannot edit files")]
    ReadOnly,
    #[error("unknown tool {0}")]
    UnknownTool(String),
    #[error("invalid arguments: {0}")]
    Arguments(#[from] serde_json::Error),
    #[error("{0} is outside the project directory")]
    OutsideProject(String),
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
    timeout_seconds: u64,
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
            let text = read_text(&self.resolve(&shown)?, &shown)?;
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
                    "Run a bash command in the project directory. It is stopped after \
                     timeout_seconds, so allow enough time for slow commands such as builds \
                     and little for quick ones. {persistence} \
                     Make independent tool calls in the same answer: they all run at the same \
                     time. When a call depends on another, wait for that result first."
                ),
                json!({
                    "command": text(),
                    "timeout_seconds": { "type": "integer", "minimum": 1 },
                }),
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

    pub async fn run(&self, call: &FunctionCall, max_output_bytes: usize) -> ToolOutput {
        let arguments = &call.unvalidated_arguments;
        let result = match call.name.as_str() {
            "read" => self.read(arguments, max_output_bytes),
            "shell" => self.shell(arguments, max_output_bytes).await,
            "edit" if self.access() == Access::ReadOnly => Err(ToolError::ReadOnly),
            "edit" => self.edit(arguments),
            name => Err(ToolError::UnknownTool(name.into())),
        };
        result.unwrap_or_else(failure)
    }

    fn read(&self, arguments: &str, max_output_bytes: usize) -> Result<ToolOutput, ToolError> {
        let ReadArguments { path, start_line } = serde_json::from_str(arguments)?;
        let text = read_text(&self.resolve(&path)?, &path)?;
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

    async fn shell(
        &self,
        arguments: &str,
        max_output_bytes: usize,
    ) -> Result<ToolOutput, ToolError> {
        let ShellArguments {
            command,
            timeout_seconds,
        } = serde_json::from_str(arguments)?;
        let timeout = Duration::from_secs(timeout_seconds);
        let result = self
            .sandbox
            .run(&command, timeout, max_output_bytes)
            .await
            .map_err(ToolError::Sandbox)?;
        let status = match result.exit {
            Exit::Code(code) => format!("[exit code {code}]"),
            Exit::Signal(signal) => format!("[killed by signal {signal}]"),
            Exit::TimedOut(limit) => format!("[stopped after {} seconds]", limit.as_secs()),
        };
        let mut content = result.output;
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(&status);
        Ok(ToolOutput {
            content,
            is_error: result.exit != Exit::Code(0),
        })
    }

    fn edit(&self, arguments: &str) -> Result<ToolOutput, ToolError> {
        let EditArguments {
            path,
            old_text,
            new_text,
        } = serde_json::from_str(arguments)?;
        let file = self.resolve(&path)?;
        let failed = |source| ToolError::File {
            path: path.clone(),
            source,
        };

        if old_text.is_empty() {
            if file.exists() {
                return Err(ToolError::AlreadyExists(path));
            }
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent).map_err(failed)?;
            }
            fs::write(&file, new_text).map_err(failed)?;
            return Ok(success(format!("created {path}")));
        }

        let text = read_text(&file, &path)?;
        match text.matches(&old_text).count() {
            0 => Err(ToolError::NoMatch(path)),
            1 => {
                fs::write(&file, text.replacen(&old_text, &new_text, 1)).map_err(failed)?;
                Ok(success(format!("edited {path}")))
            }
            count => Err(ToolError::ManyMatches { path, count }),
        }
    }

    fn resolve(&self, requested: &str) -> Result<PathBuf, ToolError> {
        let outside = || ToolError::OutsideProject(requested.into());
        let path = self.project().join(requested);
        if path.components().any(|part| part == Component::ParentDir) {
            return Err(outside());
        }
        let existing = path
            .ancestors()
            .find(|ancestor| ancestor.symlink_metadata().is_ok())
            .ok_or_else(outside)?;
        let resolved = existing.canonicalize().map_err(|source| ToolError::File {
            path: requested.into(),
            source,
        })?;
        if !resolved.starts_with(self.project()) {
            return Err(outside());
        }
        match path.strip_prefix(existing) {
            Ok(missing) if !missing.as_os_str().is_empty() => Ok(resolved.join(missing)),
            _ => Ok(resolved),
        }
    }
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

fn read_text(file: &Path, shown_path: &str) -> Result<String, ToolError> {
    let failed = |source| ToolError::File {
        path: shown_path.into(),
        source,
    };
    let metadata = fs::metadata(file).map_err(failed)?;
    if !metadata.is_file() {
        return Err(ToolError::NotAFile(shown_path.into()));
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(ToolError::TooLarge(shown_path.into()));
    }
    String::from_utf8(fs::read(file).map_err(failed)?)
        .map_err(|_| ToolError::Binary(shown_path.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SandboxConfig;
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
        tools
            .run(
                &FunctionCall {
                    name: name.into(),
                    unvalidated_arguments: arguments.to_string(),
                },
                12_000,
            )
            .await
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
        assert_eq!(names, ["read", "shell"]);

        for arguments in [edit("a.txt", "x", "y"), edit("new.txt", "", "y")] {
            assert!(call(&tools, "edit", arguments).await.is_error);
        }
        let command = "cat a.txt; echo y > /tmp/b && cat /tmp/b; echo y > a.txt";
        let arguments = json!({ "command": command, "timeout_seconds": 20 });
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
            assert!(output.content.contains("outside the project"), "{output:?}");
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
            Err(ToolError::OutsideProject(_))
        ));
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
    async fn shell_reports_the_exit_code() {
        let (_root, tools) = fixture();
        let output = call(
            &tools,
            "shell",
            json!({ "command": "printf hi; exit 2", "timeout_seconds": 20 }),
        )
        .await;
        assert_eq!(output.content, "hi\n[exit code 2]");
        assert!(output.is_error);
    }
}
