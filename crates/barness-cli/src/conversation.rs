use std::error::Error;
use std::path::PathBuf;

use barness_core::agent::Agent;
use barness_core::model::{Message, ModelClient};
use barness_core::runner::{self, AgentHandle, SessionUpdate};
use barness_core::session::{Session, SessionSummary};
use barness_core::tools::Tools;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Choice {
    New,
    Latest,
    Number(i64),
}

pub struct Conversations {
    pub database: PathBuf,
    pub start: PathBuf,
    pub model: ModelClient,
    pub tools: Tools,
    pub system_prompt: String,
}

pub struct Conversation {
    pub agent: AgentHandle,
    pub updates: UnboundedReceiver<SessionUpdate>,
    pub earlier: Vec<Message>,
    pub prompts: Vec<String>,
}

impl Conversations {
    pub fn open(&self, choice: Choice) -> Result<Conversation, Box<dyn Error>> {
        let project = self.tools.project();
        let session = match choice {
            Choice::New => Session::create(&self.database, project, None)?,
            Choice::Latest => {
                let latest = self.list()?.into_iter().next();
                let latest = latest.ok_or("there is no session to continue in this project")?;
                Session::resume(&self.database, project, latest.id)?
            }
            Choice::Number(id) => Session::resume(&self.database, project, id)?,
        };
        let earlier = session.messages().to_vec();
        let prompts = session.recent_prompts()?;
        let agent = Agent::new(
            self.model.clone(),
            self.tools.clone(),
            session,
            self.system_prompt.clone(),
            self.tools.project_instructions(&self.start)?,
        );
        let (sender, updates) = unbounded_channel();
        Ok(Conversation {
            agent: runner::start(agent, sender),
            updates,
            earlier,
            prompts,
        })
    }

    pub fn list(&self) -> Result<Vec<SessionSummary>, Box<dyn Error>> {
        Ok(Session::list(&self.database, self.tools.project())?)
    }
}
