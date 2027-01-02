use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::session::Outcome;

const PLAN_NOTE: &str = include_str!("plan_note.md");
const BUILD_NOTE: &str = include_str!("build_note.md");

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    #[default]
    Build,
    Plan,
}

impl Mode {
    pub fn other(self) -> Self {
        match self {
            Self::Build => Self::Plan,
            Self::Plan => Self::Build,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Plan => "plan",
        }
    }

    pub(crate) fn note(self) -> &'static str {
        match self {
            Self::Build => BUILD_NOTE,
            Self::Plan => PLAN_NOTE,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Prompt {
    pub text: String,
    pub mode: Mode,
    pub model: String,
    pub skill: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NeedsInput {
    pub session: i64,
    pub project: PathBuf,
    pub outcome: Outcome,
}

impl NeedsInput {
    pub(crate) fn note(&self) -> String {
        let Self {
            session,
            project,
            outcome,
        } = self;
        let outcome = match outcome {
            Outcome::Finished => "it finished".into(),
            Outcome::Failed(problem) => format!("it failed: {problem}"),
            Outcome::Cancelled => "it was stopped".into(),
        };
        format!(
            "Session {session} in {} needs input: {outcome}. This was not written by the \
             user. Run barness read {session} to see its answer.",
            project.display()
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Prompt(Prompt),
    NeedsInput(NeedsInput),
}

#[cfg(test)]
impl From<&str> for Prompt {
    fn from(text: &str) -> Self {
        Self {
            text: text.into(),
            mode: Mode::Build,
            model: crate::agent::tests::MODEL.into(),
            skill: None,
        }
    }
}
