use std::path::Path;

use serde::Deserialize;
use serde_json::json;

use super::{ToolError, ToolOutput, Tools, files, spec, success};
use crate::model::ToolSpec;
use crate::sandbox::OUTPUT_FOLDER;

pub const NAME: &str = "read";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arguments {
    path: String,
    start_line: usize,
}

pub fn tool_spec() -> ToolSpec {
    spec(
        NAME,
        "Read a text file, starting at a line number. Use start_line 1 for the beginning.",
        json!({
            "path": { "type": "string" },
            "start_line": { "type": "integer", "minimum": 1 },
        }),
    )
}

impl Arguments {
    pub fn run(self, tools: &Tools, max_output_bytes: usize) -> Result<ToolOutput, ToolError> {
        let Self { path, start_line } = self;
        let text = match Path::new(&path).strip_prefix(OUTPUT_FOLDER) {
            Ok(file) => files::read_text_in(&files::open(tools.sandbox.outputs())?, file, &path)?,
            Err(_) => match tools.sandbox.personal_skill(Path::new(&path)) {
                Some((skill, file)) => files::read_text_in(&skill, &file, &path)?,
                None => files::read_text(tools.project(), &path)?,
            },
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
}

#[cfg(test)]
mod tests {
    use crate::tools::tests::{call, edit, fixture};
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn personal_skills_can_be_read_and_run_but_not_changed() {
        let (_root, tools) = fixture();
        let home = tools.project().parent().unwrap();
        let skill = home.join(".agents/skills/pdf");
        let source = home.join("elsewhere");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        symlink(&source, &skill).unwrap();
        symlink(home.join("secret"), source.join("leak")).unwrap();
        fs::write(source.join("SKILL.md"), "instructions").unwrap();
        fs::write(source.join("run.sh"), "echo ran").unwrap();
        let read = |file: &str| json!({ "path": skill.join(file), "start_line": 1 });
        let shown = call(&tools, "read", read("SKILL.md")).await;
        assert_eq!(shown.content, "instructions");
        for file in ["leak", "../../../secret"] {
            assert!(
                call(&tools, "read", read(file)).await.ending.is_error(),
                "{file}"
            );
        }

        let folder = skill.display();
        let command = format!("bash {folder}/run.sh; touch {folder}/new; cat {folder}/leak");
        let arguments = json!({ "command": command, "background": false });
        let output = call(&tools, "shell", arguments).await;
        assert!(output.content.starts_with("ran\n"), "{output:?}");
        assert!(output.ending.is_error() && !source.join("new").exists());
        let path = skill.join("SKILL.md").display().to_string();
        let changed = call(&tools, "edit", edit(&path, "instructions", "x")).await;
        assert!(changed.ending.is_error(), "{changed:?}");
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
            assert!(!page.ending.is_error(), "{page:?}");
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
}
