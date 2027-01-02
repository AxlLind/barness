use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::agent::Agent;
use crate::config::{Config, ConfigError};
use crate::conversation::Conversation;
use crate::model::{ModelClient, ModelError};
use crate::sandbox::{Sandbox, SandboxError, ServerAccess, find_project};
use crate::session::{Session, SessionError, SessionSummary};
use crate::skills::{FoundSkills, SkillFinder};
use crate::tools::{ToolError, Tools};

const DATABASE: &str = ".local/share/barness/barness.db";
const ORCHESTRATOR_FOLDER: &str = ".local/share/barness/orchestrator";
const ORCHESTRATOR_PROMPT: &str = include_str!("orchestrator_prompt.md");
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
    default_model: String,
    tools: Tools,
    system_prompt: String,
    user_instructions: Option<String>,
    server: Option<ServerAccess>,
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
            user_instructions,
            default_model,
            models,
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
            default_model,
            model: ModelClient::new(models)?,
            tools: Tools::new(Sandbox::new(&project, home, sandbox)?),
            system_prompt,
            user_instructions,
            server: None,
        })
    }

    pub fn orchestrator(home: &Path, is_new: bool) -> Result<(Self, i64), HarnessError> {
        let folder = home.join(ORCHESTRATOR_FOLDER);
        fs::create_dir_all(&folder)?;
        let harness = Self::open(home, &folder)?;
        let session = match Session::orchestrator(&harness.database)? {
            Some(session) if !is_new => session,
            _ => Session::create_orchestrator(&harness.database, harness.project())?,
        };
        Ok((harness, session))
    }

    pub fn orchestrator_session(home: &Path) -> Result<Option<i64>, HarnessError> {
        Ok(Session::orchestrator(&home.join(DATABASE))?)
    }

    pub fn is_orchestrator(home: &Path, session: i64) -> Result<bool, HarnessError> {
        Ok(Session::is_orchestrator(&home.join(DATABASE), session)?)
    }

    pub fn with_server(self, server: ServerAccess) -> Self {
        Self {
            server: Some(server),
            ..self
        }
    }

    pub fn project(&self) -> &Path {
        self.tools.project()
    }

    pub fn models(&self) -> Vec<String> {
        self.model.names().map(str::to_owned).collect()
    }

    pub fn default_model(&self) -> &str {
        &self.default_model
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
        self.converse(Session::create(&self.database, self.project())?)
    }

    pub fn resume(&self, session: i64) -> Result<Conversation, HarnessError> {
        self.converse(Session::resume(&self.database, self.project(), session)?)
    }

    fn system_prompt(&self, is_orchestrator: bool) -> String {
        let mut prompt = match is_orchestrator {
            true => ORCHESTRATOR_PROMPT.to_owned(),
            false => format!("{}\n", self.system_prompt.trim_end()),
        };
        if let Some(instructions) = &self.user_instructions {
            prompt.push_str(&format!(
                "\n<user_instructions>\nThese are the user's own rules for every project. \
                 Follow them.\n\n{instructions}\n</user_instructions>\n"
            ));
        }
        prompt
    }

    fn tools_for(&self, session: i64) -> Result<(Tools, bool), HarnessError> {
        let tools = self.tools.for_session(session);
        Ok(match &self.server {
            Some(server) if Session::orchestrator(&self.database)? == Some(session) => {
                (tools.with_server(server.clone()), true)
            }
            _ => (tools, false),
        })
    }

    fn converse(&self, session: Session) -> Result<Conversation, HarnessError> {
        let (tools, is_orchestrator) = self.tools_for(session.id())?;
        let system_prompt = self.system_prompt(is_orchestrator);
        let agent = Agent::new(
            self.model.clone(),
            self.default_model.clone(),
            tools,
            session,
            self.skills.clone(),
            system_prompt,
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
    use crate::tools::tests::call;
    use serde_json::json;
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

        let mut session = Session::create(&outer.database, outer.project()).unwrap();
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

    #[tokio::test]
    async fn only_the_newest_orchestrator_reaches_the_server() {
        let home = tempfile::tempdir().unwrap();
        let socket = home.path().join("socket");
        fs::write(&socket, "").unwrap();
        let (harness, earlier) = Harness::orchestrator(home.path(), false).unwrap();
        let (_, newest) = Harness::orchestrator(home.path(), true).unwrap();
        let harness = harness.with_server(ServerAccess {
            socket,
            program: "/usr/bin/true".into(),
        });
        let normal = Session::create(&harness.database, harness.project()).unwrap();
        for (session, expected) in [(newest, true), (earlier, false), (normal.id(), false)] {
            let (tools, is_orchestrator) = harness.tools_for(session).unwrap();
            let script = json!({ "command": "test -e /run/barness", "background": false });
            let has_access = !call(&tools, "shell", script).await.ending.is_error();
            assert_eq!((has_access, is_orchestrator), (expected, expected));
        }
    }

    #[test]
    fn the_orchestrator_gets_its_own_prompt_and_the_user_rules() {
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join(".config/barness");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("AGENTS.md"), "use tabs").unwrap();
        let (harness, _) = Harness::orchestrator(home.path(), false).unwrap();
        let general = Config::default().system_prompt;
        let orchestrator = harness.system_prompt(true);
        assert!(orchestrator.starts_with(ORCHESTRATOR_PROMPT));
        assert!(!orchestrator.contains(general.lines().next().unwrap()));
        assert!(orchestrator.contains("use tabs"));
        let session = harness.system_prompt(false);
        assert!(session.starts_with(general.trim_end()));
        assert!(session.contains("use tabs"));
    }
}
