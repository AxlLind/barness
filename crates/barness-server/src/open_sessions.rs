use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use barness_core::{Conversation, Harness, HarnessError, Update};
use tokio::sync::mpsc::{
    Receiver, Sender, UnboundedReceiver, UnboundedSender, channel, unbounded_channel,
};

use crate::protocol::{Command, Joined, Reply, line};

const MAX_UNREAD_LINES: usize = 10_000;

pub enum Visit {
    Join(Sender<String>),
    Command(Command),
    Leave,
}

struct OpenSession {
    project: PathBuf,
    visits: UnboundedSender<Visit>,
    is_working: bool,
}

#[derive(Clone, Default)]
pub struct OpenSessions(Arc<Mutex<HashMap<i64, OpenSession>>>);

impl OpenSessions {
    fn lock(&self) -> MutexGuard<'_, HashMap<i64, OpenSession>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn is_working(&self, session: i64) -> bool {
        self.lock()
            .get(&session)
            .is_some_and(|open| open.is_working)
    }

    pub fn is_any_working(&self) -> bool {
        self.lock().values().any(|open| open.is_working)
    }

    pub fn join(
        &self,
        harness: &Harness,
        session: Option<i64>,
    ) -> Result<(UnboundedSender<Visit>, Receiver<String>), HarnessError> {
        let mut open_sessions = self.lock();
        let open = session
            .and_then(|session| open_sessions.get(&session))
            .filter(|open| open.project == harness.project());
        let visits = match open {
            Some(open) => open.visits.clone(),
            None => {
                let conversation = match session {
                    Some(session) => harness.resume(session)?,
                    None => harness.start()?,
                };
                let (visits, received) = unbounded_channel();
                let open = OpenSession {
                    project: harness.project().into(),
                    visits: visits.clone(),
                    is_working: false,
                };
                open_sessions.insert(conversation.session(), open);
                let joined = joined(&conversation, harness.project());
                tokio::spawn(host(conversation, joined, received, self.clone()));
                visits
            }
        };
        let (client, lines) = channel(MAX_UNREAD_LINES);
        let _ = visits.send(Visit::Join(client));
        Ok((visits, lines))
    }

    fn set_working(&self, session: i64, is_working: bool) {
        if let Some(open) = self.lock().get_mut(&session) {
            open.is_working = is_working;
        }
    }

    fn close_if_unused(&self, session: i64, visits: &UnboundedReceiver<Visit>) -> bool {
        let mut open_sessions = self.lock();
        let is_unused = visits.is_empty()
            && open_sessions
                .get(&session)
                .is_some_and(|open| !open.is_working);
        if is_unused {
            open_sessions.remove(&session);
        }
        is_unused
    }
}

fn joined(conversation: &Conversation, project: &Path) -> Joined {
    Joined {
        session: conversation.session(),
        project: project.into(),
        history: conversation.history().to_vec(),
        last_outcome: conversation.last_outcome().cloned(),
        updates: Vec::new(),
    }
}

async fn host(
    mut conversation: Conversation,
    mut joined: Joined,
    mut visits: UnboundedReceiver<Visit>,
    open_sessions: OpenSessions,
) {
    let session = joined.session;
    let mut clients: Vec<Sender<String>> = Vec::new();
    let mut has_unseen_messages = false;
    loop {
        tokio::select! {
            Some(visit) = visits.recv() => match visit {
                Visit::Join(client) => {
                    if let Ok(line) = line(&Reply::Ok(&joined)) && client.try_send(line).is_ok() {
                        clients.push(client);
                        has_unseen_messages = false;
                    }
                }
                Visit::Command(Command::Send(message)) => {
                    conversation.send(message);
                    open_sessions.set_working(session, true);
                }
                Visit::Command(Command::Cancel) => conversation.cancel(),
                Visit::Leave => clients.retain(|client| !client.is_closed()),
            },
            update = conversation.next() => {
                let Some(update) = update else {
                    open_sessions.lock().remove(&session);
                    return;
                };
                if let Ok(line) = line(&update) {
                    clients.retain(|client| client.try_send(line.clone()).is_ok());
                }
                if let Update::Stopped { unread, .. } = &update {
                    open_sessions.set_working(session, conversation.is_working());
                    has_unseen_messages = clients.is_empty() && !unread.is_empty();
                }
                joined.record(update);
            }
        }
        if clients.is_empty()
            && !has_unseen_messages
            && open_sessions.close_if_unused(session, &visits)
        {
            return;
        }
    }
}
