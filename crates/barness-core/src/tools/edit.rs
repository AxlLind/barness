use serde::Deserialize;
use serde_json::json;

use super::{ToolError, ToolOutput, Tools, files, spec, success};
use crate::model::ToolSpec;

pub const NAME: &str = "edit";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arguments {
    path: String,
    old_text: String,
    new_text: String,
}

pub fn tool_spec() -> ToolSpec {
    spec(
        NAME,
        "Replace old_text with new_text in a file. old_text must match exactly once. \
         To create a new file, leave old_text empty.",
        json!({
            "path": { "type": "string" },
            "old_text": { "type": "string" },
            "new_text": { "type": "string" },
        }),
    )
}

impl Arguments {
    pub fn run(self, tools: &Tools) -> Result<ToolOutput, ToolError> {
        let Self {
            path,
            old_text,
            new_text,
        } = self;
        let project = files::open(tools.project())?;
        let file = files::inside(tools.project(), &path);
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

        let text = files::read_text(tools.project(), &path)?;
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
}

#[cfg(test)]
mod tests {
    use crate::tools::tests::{call, edit, fixture};
    use serde_json::json;
    use std::fs;

    #[tokio::test]
    async fn creates_edits_and_reads_a_file() {
        let (_root, tools) = fixture();
        let created = call(&tools, "edit", edit("src/a.txt", "", "one\ntwo\n")).await;
        assert!(!created.ending.is_error(), "{created:?}");
        let edited = call(&tools, "edit", edit("src/a.txt", "two", "2")).await;
        assert!(!edited.ending.is_error(), "{edited:?}");
        let from_start = json!({ "path": "src/a.txt", "start_line": 1 });
        assert_eq!(call(&tools, "read", from_start).await.content, "one\n2\n");
        let absolute = json!({ "path": tools.project().join("src/a.txt"), "start_line": 2 });
        assert_eq!(call(&tools, "read", absolute).await.content, "2\n");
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
            assert!(output.ending.is_error(), "{output:?}");
            assert!(output.content.contains(expected), "{output:?}");
        }
        assert_eq!(fs::read_to_string(file).unwrap(), "x x");
    }
}
