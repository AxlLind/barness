use std::collections::HashMap;

use serde::Deserialize;
use serde_json::json;
use tokio::task::{Id, JoinError, JoinSet};

use crate::model::ToolSpec;
use crate::tools::spec;

pub(crate) const TOOL: &str = "subagent";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Explore,
    General,
}

impl Kind {
    pub(crate) fn instructions(self) -> &'static str {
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
pub(crate) struct Arguments {
    #[serde(rename = "type")]
    pub(crate) kind: Kind,
    pub(crate) description: String,
    pub(crate) prompt: String,
}

pub(crate) fn tool_spec() -> ToolSpec {
    spec(
        TOOL,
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

#[derive(Debug, PartialEq)]
pub(crate) struct Finished {
    pub(crate) session: i64,
    pub(crate) description: String,
    pub(crate) result: Result<String, String>,
}

#[derive(Default)]
pub(crate) struct Subagents {
    tasks: JoinSet<Result<String, String>>,
    running: HashMap<Id, (i64, String)>,
}

impl Subagents {
    pub(crate) fn count(&self) -> usize {
        self.running.len()
    }

    pub(crate) fn start(
        &mut self,
        session: i64,
        description: String,
        work: impl Future<Output = Result<String, String>> + Send + 'static,
    ) {
        let task = self.tasks.spawn(work);
        self.running.insert(task.id(), (session, description));
    }

    pub(crate) fn try_next(&mut self) -> Option<Finished> {
        let joined = self.tasks.try_join_next_with_id()?;
        self.finished(joined)
    }

    pub(crate) async fn next(&mut self) -> Option<Finished> {
        let joined = self.tasks.join_next_with_id().await?;
        self.finished(joined)
    }

    pub(crate) async fn stop(&mut self) {
        self.tasks.shutdown().await;
        self.running.clear();
    }

    fn finished(
        &mut self,
        joined: Result<(Id, Result<String, String>), JoinError>,
    ) -> Option<Finished> {
        let (task, result) = match joined {
            Ok(finished) => finished,
            Err(error) => (error.id(), Err("it crashed".into())),
        };
        let (session, description) = self.running.remove(&task)?;
        Some(Finished {
            session,
            description,
            result,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_crash_is_reported_like_any_other_failure() {
        let mut subagents = Subagents::default();
        subagents.start(7, "parse".into(), async { panic!("expected by this test") });
        let finished = subagents.next().await.unwrap();
        assert_eq!(
            (finished.session, finished.description.as_str()),
            (7, "parse")
        );
        assert!(finished.result.is_err());
        assert_eq!(subagents.count(), 0);
        assert_eq!(subagents.next().await, None);
    }
}
