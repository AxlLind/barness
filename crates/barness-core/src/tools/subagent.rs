use serde::Deserialize;
use serde_json::json;

use super::spec;
use crate::model::ToolSpec;

pub const NAME: &str = "subagent";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Explore,
    General,
}

impl Kind {
    pub fn instructions(self) -> &'static str {
        match self {
            Self::Explore => {
                "You are a subagent that investigates. You cannot change the project. \
                 Your final answer is the only thing the agent that started you will see, \
                 so include what you found, with file paths and line numbers as evidence. \
                 Nobody can answer questions, so make reasonable choices yourself."
            }
            Self::General => {
                "You are a subagent that completes one task. Other agents may be working in the \
                 same project, so change only what your task needs. \
                 Your final answer is the only thing the agent that started you will see, \
                 so say what you changed, how you verified it, and what is left. \
                 Nobody can answer questions, so make reasonable choices yourself."
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arguments {
    #[serde(rename = "type")]
    pub kind: Kind,
    pub description: String,
    pub prompt: String,
}

pub fn tool_spec() -> ToolSpec {
    spec(
        NAME,
        "Start a subagent that works on a task in the background while you continue. \
         Type explore can read files and run commands but cannot change the project. \
         Type general can also edit files. Subagents share the project directory, so never let two \
         agents change the same files. A subagent sees nothing of this conversation, so put \
         everything it needs in the prompt. The description is a few words for the user. \
         This returns immediately and the report arrives later as a message. Do not check on \
         subagents or repeat their work. If you have nothing else to do, end your turn, and you \
         will continue when a report arrives.",
        json!({
            "type": { "type": "string", "enum": ["explore", "general"] },
            "description": { "type": "string" },
            "prompt": { "type": "string" },
        }),
    )
}
