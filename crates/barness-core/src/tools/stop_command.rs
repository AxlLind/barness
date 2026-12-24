use serde::Deserialize;
use serde_json::json;

use super::spec;
use crate::model::ToolSpec;

pub const NAME: &str = "stop_command";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arguments {
    pub command: u64,
}

pub fn tool_spec() -> ToolSpec {
    spec(
        NAME,
        "Stop a command that runs in the background. Before you finish, stop those that \
         nobody needs any more.",
        json!({ "command": { "type": "integer" } }),
    )
}
