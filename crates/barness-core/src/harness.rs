use std::io;
use std::path::{Path, PathBuf};

use crate::agent::Agent;
use crate::config::{Config, ConfigError};
use crate::conversation::Conversation;
use crate::model::{ModelClient, ModelError};
use crate::sandbox::{Sandbox, SandboxError, find_project};
use crate::session::{Session, SessionError, SessionSummary};
use crate::skills::{FoundSkills, SkillFinder};
use crate::tools::{ToolError, Tools};

const DATABASE: &str = ".local/share/barness/barness.db";

#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("cannot open the starting folder: {0}")]
    Folder(#[from] io::Error),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("cannot load the project instructions: {0}")]
    Instructions(#[from] ToolError),
}

pub struct Harness {
    start: PathBuf,
    skills: SkillFinder,
    database: PathBuf,
    model: ModelClient,
    tools: Tools,
    system_prompt: String,
}

pub fn all_sessions(home: &Path) -> Result<Vec<SessionSummary>, HarnessError> {
    Ok(Session::list(&home.join(DATABASE), None)?)
}

pub fn project_of(home: &Path, session: i64) -> Result<PathBuf, HarnessError> {
    Ok(Session::project_of(&home.join(DATABASE), session)?)
}

impl Harness {
    pub fn open(home: &Path, start: &Path) -> Result<Self, HarnessError> {
        let start = start.canonicalize()?;
        let real_home = home.canonicalize()?;
        let project = find_project(&start, &real_home);
        let Config {
            mut system_prompt,
            model,
            sandbox,
        } = Config::load(home)?;
        if start != project {
            system_prompt.push_str(&format!(
                "\n\nThe user started you in {}, which is inside the project.\n",
                start.display()
            ));
        }
        Ok(Self {
            skills: SkillFinder {
                home: real_home,
                project: project.clone(),
                start: start.clone(),
            },
            start,
            database: home.join(DATABASE),
            model: ModelClient::new(model)?,
            tools: Tools::new(Sandbox::new(&project, home, sandbox)?),
            system_prompt,
        })
    }

    pub fn project(&self) -> &Path {
        self.tools.project()
    }

    pub fn sessions(&self) -> Result<Vec<SessionSummary>, HarnessError> {
        Ok(Session::list(&self.database, Some(self.project()))?)
    }

    pub fn recent_prompts(&self) -> Result<Vec<String>, HarnessError> {
        Ok(Session::recent_prompts(&self.database, self.project())?)
    }

    pub fn skills(&self) -> FoundSkills {
        self.skills.find()
    }

    pub fn start(&self) -> Result<Conversation, HarnessError> {
        self.converse(Session::create(&self.database, self.project(), None)?)
    }

    pub fn resume(&self, session: i64) -> Result<Conversation, HarnessError> {
        self.converse(Session::resume(&self.database, self.project(), session)?)
    }

    fn converse(&self, session: Session) -> Result<Conversation, HarnessError> {
        let agent = Agent::new(
            self.model.clone(),
            self.tools.for_session(session.id()),
            session,
            self.skills.clone(),
            self.system_prompt.clone(),
            self.tools.project_instructions(&self.start)?,
        );
        Ok(Conversation::start(agent)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Event;
    use crate::model::Message;
    use std::fs;

    #[tokio::test]
    async fn sessions_belong_to_the_project_around_the_starting_folder() {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("project");
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir(project.join("src")).unwrap();
        let outer = Harness::open(home.path(), &project).unwrap();
        let inner = Harness::open(home.path(), &project.join("src")).unwrap();
        assert_eq!(outer.project(), inner.project());
        assert!(!outer.system_prompt.contains("started you in"));
        assert!(inner.system_prompt.contains("project/src, which is inside"));

        let mut session = Session::create(&outer.database, outer.project(), None).unwrap();
        session.append(Message::user("hello")).unwrap();
        let id = session.id();
        drop(session);
        assert_eq!(inner.sessions().unwrap()[0].id, id);
        assert_eq!(inner.recent_prompts().unwrap(), ["hello"]);

        let resumed = inner.resume(id).unwrap();
        assert_eq!(resumed.session(), id);
        assert_eq!(resumed.history(), [Event::UserMessage("hello".into())]);
        let started = inner.start().unwrap();
        assert_ne!(started.session(), id);
        assert!(started.history().is_empty());
        assert!(inner.resume(id + 100).is_err());
    }
}
