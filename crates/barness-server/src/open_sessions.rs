use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use barness_core::{Conversation, Event, Harness, HarnessError, Outcome, Prompt, Update};
use tokio::sync::mpsc::{
    Receiver, Sender, UnboundedReceiver, UnboundedSender, channel, unbounded_channel,
};

use crate::protocol::{Command, Joined, Reply, line};

const MAX_UNREAD_LINES: usize = 10_000;

pub enum Visit {
    Join(Sender<String>),
    Command(Command),
    Notify(String),
    Leave,
}

struct OpenSession {
    project: PathBuf,
    visits: UnboundedSender<Visit>,
    is_working: bool,
    commands: usize,
    awaited_commands: usize,
}

impl OpenSession {
    fn is_busy(&self) -> bool {
        self.is_working || self.commands > 0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NeedsInput {
    pub session: i64,
    pub outcome: Outcome,
}

#[derive(Clone)]
pub struct OpenSessions {
    sessions: Arc<Mutex<HashMap<i64, OpenSession>>>,
    needing_input: UnboundedSender<NeedsInput>,
}

impl OpenSessions {
    pub fn new(needing_input: UnboundedSender<NeedsInput>) -> Self {
        Self {
            sessions: Arc::default(),
            needing_input,
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<i64, OpenSession>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn is_working(&self, session: i64) -> bool {
        self.lock()
            .get(&session)
            .is_some_and(|open| open.is_working)
    }

    pub fn commands(&self, session: i64) -> usize {
        self.lock().get(&session).map_or(0, |open| open.commands)
    }

    pub fn is_waiting(&self, session: i64) -> bool {
        self.lock()
            .get(&session)
            .is_some_and(|open| !open.is_working && open.awaited_commands > 0)
    }

    pub fn is_any_busy(&self) -> bool {
        self.lock().values().any(OpenSession::is_busy)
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
                    commands: 0,
                    awaited_commands: 0,
                };
                open_sessions.insert(conversation.session(), open);
                let joined = joined(&conversation);
                tokio::spawn(host(conversation, joined, received, self.clone()));
                visits
            }
        };
        let (client, lines) = channel(MAX_UNREAD_LINES);
        let _ = visits.send(Visit::Join(client));
        Ok((visits, lines))
    }

    fn change(&self, session: i64, change: impl FnOnce(&mut OpenSession)) {
        if let Some(open) = self.lock().get_mut(&session) {
            change(open);
        }
    }

    fn close_if_unused(&self, session: i64, visits: &UnboundedReceiver<Visit>) -> bool {
        let mut open_sessions = self.lock();
        let is_unused = visits.is_empty()
            && open_sessions
                .get(&session)
                .is_some_and(|open| !open.is_busy());
        if is_unused {
            open_sessions.remove(&session);
        }
        is_unused
    }
}

fn joined(conversation: &Conversation) -> Joined {
    Joined {
        session: conversation.session(),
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
    let mut unreported: Option<Outcome> = None;
    loop {
        tokio::select! {
            Some(visit) = visits.recv() => match visit {
                Visit::Join(client) => {
                    if let Ok(line) = line(&Reply::Ok(&joined)) && client.try_send(line).is_ok() {
                        clients.push(client);
                        has_unseen_messages = false;
                    }
                }
                Visit::Notify(text) => {
                    conversation.send(Prompt {
                        text,
                        mode: joined.mode(),
                        skill: None,
                    });
                    open_sessions.change(session, |open| open.is_working = true);
                }
                Visit::Command(Command::Send(prompt)) => {
                    conversation.send(prompt);
                    open_sessions.change(session, |open| open.is_working = true);
                }
                Visit::Command(Command::Cancel) => conversation.cancel(),
                Visit::Command(Command::StopCommands) => conversation.stop_commands(),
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
                match &update {
                    Update::Started { .. } => {
                        unreported = None;
                        open_sessions.change(session, |open| open.is_working = true);
                    }
                    Update::Stopped { outcome, unread } => {
                        unreported = (*outcome != Outcome::Cancelled).then(|| outcome.clone());
                        let is_working = conversation.is_working();
                        open_sessions.change(session, |open| open.is_working = is_working);
                        has_unseen_messages = clients.is_empty() && !unread.is_empty();
                    }
                    Update::Progress(Event::CommandsRunning { count, awaited }) => {
                        open_sessions.change(session, |open| {
                            open.commands = *count;
                            open.awaited_commands = *awaited;
                        });
                    }
                    _ => {}
                }
                joined.record(update);
            }
        }
        if clients.is_empty()
            && !conversation.is_working()
            && !open_sessions.is_waiting(session)
            && let Some(outcome) = unreported.take()
        {
            let _ = open_sessions
                .needing_input
                .send(NeedsInput { session, outcome });
        }
        if clients.is_empty()
            && !has_unseen_messages
            && open_sessions.close_if_unused(session, &visits)
        {
            return;
        }
    }
}
