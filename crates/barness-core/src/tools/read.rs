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
            Err(_) => files::read_text(tools.project(), &path)?,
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
    use crate::tools::tests::{call, fixture};
    use serde_json::json;
    use std::fs;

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
}
